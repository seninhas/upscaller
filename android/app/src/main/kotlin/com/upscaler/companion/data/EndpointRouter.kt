package com.upscaler.companion.data

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.selects.select
import kotlinx.coroutines.withTimeoutOrNull
import java.io.IOException
import java.net.NoRouteToHostException
import java.net.SocketException
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import javax.net.ssl.SSLException

/**
 * Dual-path Happy-Eyeballs router between private LAN (`lanHost`) and Tailscale (`tailscaleHost`).
 *
 * When both hosts are configured, races `lanHost` at `t = 0 ms` and staggers `tailscaleHost` at
 * `t = +180 ms` (or starts Tailscale immediately if LAN fails with `ENETUNREACH`, `NoRouteToHost`,
 * or TLS SPKI mismatch on a foreign Wi-Fi). Caches the winning host for 60 seconds or until the
 * active network changes. When Tailscale wins and `/api/v1/health` reports a new `endpoints.lan`,
 * heals `TokenVault.lanHost`.
 */
class EndpointRouter(
    private val probeHost: suspend (cfg: ServerConfig, host: String) -> ProbeResult,
    private val onLanHealed: (String) -> Unit = {},
    private val nowMs: () -> Long = { System.currentTimeMillis() },
    private val staggerDelayMs: Long = STAGGER_DELAY_MS,
    private val cacheTtlMs: Long = CACHE_TTL_MS,
) {
    sealed class ProbeResult {
        data class Reachable(
            val reportedLan: String? = null,
            val reportedTailscale: String? = null,
        ) : ProbeResult()

        /** Immediate deterministic failure (e.g., ENETUNREACH or TLS SPKI mismatch on foreign Wi-Fi). */
        data object ImmediateFailure : ProbeResult()

        /** Timeout or generic transport error. */
        data object Failed : ProbeResult()
    }

    private data class CachedWinner(
        val host: String,
        val decidedAtMs: Long,
        val epoch: Long,
        val token: String,
    )

    private val epoch = AtomicLong(0L)
    private val cached = AtomicReference<CachedWinner?>(null)

    /** Invalidates the cached route winner (call on Wi-Fi / VPN / network transitions). */
    fun invalidate() {
        epoch.incrementAndGet()
        cached.set(null)
    }

    /** Returns the currently preferred host without blocking on network I/O. */
    fun currentHost(cfg: ServerConfig): String {
        val entry = cached.get()
        if (entry != null &&
            entry.epoch == epoch.get() &&
            entry.token == cfg.token &&
            nowMs() - entry.decidedAtMs < cacheTtlMs &&
            (entry.host == cfg.lanHost || entry.host == cfg.tailscaleHost)
        ) {
            return entry.host
        }
        return cfg.activeHost()
    }

    /** Returns the base URL (`http(s)://<active-host>:<port>`) for the currently preferred endpoint. */
    fun activeBaseUrl(config: ServerConfig): String = config.baseUrlFor(currentHost(config))

    /**
     * Resolves the fastest reachable endpoint for [cfg], caching the winner for [cacheTtlMs].
     * Returns `null` if no configured endpoint is reachable.
     */
    suspend fun resolve(cfg: ServerConfig, forceRefresh: Boolean = false): String? {
        if (!cfg.isPaired) return null
        val lan = cfg.lanHost.trim().takeIf { it.isNotEmpty() && LanGuard.isPrivateLanHost(it) }
        val ts = cfg.tailscaleHost?.trim()?.takeIf { it.isNotEmpty() && LanGuard.isPrivateLanHost(it) }

        if (!forceRefresh) {
            val entry = cached.get()
            if (entry != null &&
                entry.epoch == epoch.get() &&
                entry.token == cfg.token &&
                nowMs() - entry.decidedAtMs < cacheTtlMs &&
                (entry.host == lan || entry.host == ts)
            ) {
                return entry.host
            }
        }

        if (lan == null && ts == null) return null
        if (lan == null) {
            val res = probeHost(cfg, ts!!)
            return if (res is ProbeResult.Reachable) {
                recordWinner(ts, cfg.token)
                maybeHealLan(cfg, res.reportedLan)
                ts
            } else {
                null
            }
        }
        if (ts == null || ts == lan) {
            val res = probeHost(cfg, lan)
            return if (res is ProbeResult.Reachable) {
                recordWinner(lan, cfg.token)
                lan
            } else {
                null
            }
        }

        val currentEpoch = epoch.get()
        return coroutineScope {
            val lanImmediateFail = CompletableDeferred<Unit>()

            val lanJob = async {
                val res = probeHost(cfg, lan)
                if (res is ProbeResult.ImmediateFailure) {
                    lanImmediateFail.complete(Unit)
                }
                lan to res
            }

            val tsJob = async {
                withTimeoutOrNull(staggerDelayMs) {
                    lanImmediateFail.await()
                }
                val res = probeHost(cfg, ts)
                ts to res
            }

            // First race: wait for whichever finishes first.
            val first = select<Pair<String, ProbeResult>> {
                lanJob.onAwait { it }
                tsJob.onAwait { it }
            }

            val winner: Pair<String, ProbeResult.Reachable>? = when (val r = first.second) {
                is ProbeResult.Reachable -> {
                    if (first.first == lan) tsJob.cancel() else lanJob.cancel()
                    first.first to r
                }
                else -> {
                    // First finished with failure; wait for the other candidate.
                    val second = if (first.first == lan) tsJob.await() else lanJob.await()
                    val r2 = second.second
                    if (r2 is ProbeResult.Reachable) second.first to r2 else null
                }
            }

            if (winner != null) {
                if (epoch.get() == currentEpoch) {
                    recordWinner(winner.first, cfg.token)
                }
                if (winner.first == ts) {
                    maybeHealLan(cfg, winner.second.reportedLan)
                }
                winner.first
            } else {
                null
            }
        }
    }

    private fun recordWinner(host: String, token: String) {
        cached.set(CachedWinner(host = host, decidedAtMs = nowMs(), epoch = epoch.get(), token = token))
    }

    private fun maybeHealLan(cfg: ServerConfig, reportedLan: String?) {
        val candidate = reportedLan?.trim()?.takeIf { it.isNotEmpty() && LanGuard.isPrivateLanHost(it) } ?: return
        if (candidate != cfg.lanHost.trim()) {
            onLanHealed(candidate)
        }
    }

    companion object {
        const val STAGGER_DELAY_MS: Long = 180L
        const val CACHE_TTL_MS: Long = 60_000L

        /** Classifies whether a probe exception warrants skipping the 180 ms Tailscale stagger. */
        fun isImmediateLanFailure(t: Throwable): Boolean {
            if (t is CancellationException) throw t
            var cur: Throwable? = t
            while (cur != null) {
                if (cur is NoRouteToHostException || cur is SSLException) return true
                if (cur is SocketException) {
                    val msg = cur.message.orEmpty()
                    if (msg.contains("ENETUNREACH", ignoreCase = true) ||
                        msg.contains("Network is unreachable", ignoreCase = true) ||
                        msg.contains("EHOSTUNREACH", ignoreCase = true)
                    ) {
                        return true
                    }
                }
                cur = cur.cause
            }
            return false
        }

        /** Default production probe backed by [ApiClient.probeEndpoint]. */
        fun create(
            api: ApiClient,
            vault: TokenVault,
            diag: DiagLog? = null,
        ): EndpointRouter = EndpointRouter(
            probeHost = { cfg, host -> api.probeEndpoint(cfg, host) },
            onLanHealed = { newLan ->
                vault.updateHost(newLan)
                diag?.add("Healed LAN IP via Tailscale health: $newLan")
            },
        )
    }
}
