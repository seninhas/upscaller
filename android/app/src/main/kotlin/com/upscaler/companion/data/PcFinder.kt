package com.upscaler.companion.data

import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withTimeoutOrNull
import java.security.SecureRandom
import javax.crypto.Mac
import javax.crypto.spec.SecretKeySpec

/**
 * Finds the paired PC again after the router gave it another address.
 *
 * Any device on the network can announce any name, so a PC found this way first has to prove
 * that it knows the pairing token. Until then nothing secret is sent to it.
 */
class PcFinder(
    private val vault: TokenVault,
    private val api: ApiClient,
    private val discovery: LanDiscovery,
    private val diag: DiagLog,
) {
    private val lock = Mutex()

    /** Looks around for up to [timeoutMs]; true if the paired PC was found and its address saved. */
    suspend fun find(timeoutMs: Long = 8_000): Boolean = lock.withLock {
        if (!vault.current().isPaired) return false
        // Fast path: check any PCs already discovered by the shared LAN discovery instance.
        for (pc in discovery.found.value) {
            if (follow(pc)) return true
        }
        val seen = Channel<DiscoveredPc>(Channel.UNLIMITED)
        discovery.acquire { seen.trySend(it) }.use {
            withTimeoutOrNull(timeoutMs) {
                for (pc in seen) if (follow(pc)) return@withTimeoutOrNull true
                false
            } ?: false
        }
    }

    /** Takes over [pc]'s address if it is the paired PC. */
    suspend fun follow(pc: DiscoveredPc): Boolean {
        val cfg = vault.current()
        if (!cfg.isPaired) return false
        // Android may still remember the old address, so that one has to answer too.
        if (!api.isPairedPc(cfg.copy(lanHost = pc.host, port = pc.port))) return false
        // Paired with another PC in the meantime: leave that one alone.
        if (vault.current().token != cfg.token) return false
        if (cfg.lanHost != pc.host || cfg.port != pc.port) {
            vault.updateHost(pc.host, pc.port)
            diag.add("The PC has a new address; following it")
        }
        return true
    }
}

/** What the paired PC answers to [nonce]: proof that it knows [token]. See `identity_proof` in server.rs. */
object IdentityProof {
    fun nonce(): String = ByteArray(16).also { SecureRandom().nextBytes(it) }.hex()

    fun of(token: String, nonce: String): String {
        val mac = Mac.getInstance("HmacSHA256")
        mac.init(SecretKeySpec(token.toByteArray(Charsets.UTF_8), "HmacSHA256"))
        return mac.doFinal("upscaler-pc-v1:$nonce".toByteArray(Charsets.UTF_8)).hex()
    }

    /** Zero-MITM TOFU TLS pin bootstrap proof bound to the presented server leaf SPKI. */
    fun ofV2(token: String, nonce: String, spkiBase64Url: String): String {
        val mac = Mac.getInstance("HmacSHA256")
        mac.init(SecretKeySpec(token.toByteArray(Charsets.UTF_8), "HmacSHA256"))
        return mac.doFinal("upscaler-pc-v2:$nonce:$spkiBase64Url".toByteArray(Charsets.UTF_8)).hex()
    }

    private fun ByteArray.hex() = joinToString("") { "%02x".format(it) }
}
