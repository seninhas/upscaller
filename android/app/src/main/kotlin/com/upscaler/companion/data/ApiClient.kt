package com.upscaler.companion.data

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import okhttp3.ConnectionSpec
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody
import okhttp3.RequestBody.Companion.asRequestBody
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import okhttp3.TlsVersion
import okhttp3.sse.EventSource
import okhttp3.sse.EventSourceListener
import okhttp3.sse.EventSources
import okio.BufferedSink
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.io.IOException
import java.net.URLEncoder
import java.net.Socket
import java.security.MessageDigest
import java.security.SecureRandom
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import java.text.Normalizer
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLEngine
import javax.net.ssl.X509ExtendedTrustManager

/**
 * SPKI-pinned X509ExtendedTrustManager for TOFU TLS 1.3 communication with Officina on LAN/Tailscale.
 *
 * Includes the reflective 3-arg `checkServerTrusted(chain, authType, host): List<X509Certificate>`
 * overload required by Android's `X509TrustManagerExtensions`.
 */
class PinnedSpkiTrustManager(
    private val expectedSpkiSha256: ByteArray,
) : X509ExtendedTrustManager() {
    init {
        require(expectedSpkiSha256.size == 32) { "Expected 32-byte SPKI SHA-256 digest" }
    }

    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?) {
        throw CertificateException("Client certificates are not supported")
    }

    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?, socket: Socket?) {
        throw CertificateException("Client certificates are not supported")
    }

    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?, engine: SSLEngine?) {
        throw CertificateException("Client certificates are not supported")
    }

    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?) {
        verify(chain)
    }

    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?, socket: Socket?) {
        verify(chain)
    }

    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?, engine: SSLEngine?) {
        verify(chain)
    }

    /** Reflective overload invoked by Android's `X509TrustManagerExtensions`. */
    @Suppress("unused")
    fun checkServerTrusted(
        chain: Array<out X509Certificate>?,
        authType: String?,
        host: String?,
    ): List<X509Certificate> {
        verify(chain)
        return chain?.toList().orEmpty()
    }

    override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()

    private fun verify(chain: Array<out X509Certificate>?) {
        if (chain.isNullOrEmpty()) throw CertificateException("Server presented empty certificate chain")
        if (!SpkiPin.matchesChain(chain, expectedSpkiSha256)) {
            throw CertificateException("Server SPKI SHA-256 mismatch against pinned Officina key")
        }
    }
}

/**
 * Capture-only trust manager used exclusively during unauthenticated `GET /api/v1/verify`
 * Zero-MITM `proof_v2` pin bootstrap. Never sends `Authorization: Bearer`.
 */
internal class SpkiCaptureTrustManager : X509ExtendedTrustManager() {
    private val captured = AtomicReference<String?>(null)

    fun capturedSpki(): String? = captured.get()

    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?) {
        throw CertificateException("Client certificates are not supported")
    }

    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?, socket: Socket?) {
        throw CertificateException("Client certificates are not supported")
    }

    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?, engine: SSLEngine?) {
        throw CertificateException("Client certificates are not supported")
    }

    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?) {
        record(chain)
    }

    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?, socket: Socket?) {
        record(chain)
    }

    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?, engine: SSLEngine?) {
        record(chain)
    }

    @Suppress("unused")
    fun checkServerTrusted(
        chain: Array<out X509Certificate>?,
        authType: String?,
        host: String?,
    ): List<X509Certificate> {
        record(chain)
        return chain?.toList().orEmpty()
    }

    override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()

    private fun record(chain: Array<out X509Certificate>?) {
        val leaf = chain?.firstOrNull() ?: throw CertificateException("Server presented empty certificate chain")
        captured.set(SpkiPin.base64UrlOf(leaf))
    }
}

class ApiClient(
    private val client: OkHttpClient = defaultHttpClient(),
    private val phoneId: String = "",
    /** Files are sent in pieces of this size. The PC has each one on disk when it says so. */
    private val pieceBytes: Long = 64L * 1024 * 1024,
    /** Whether the phone currently has Cubiculum's private gallery unlocked. */
    private val isPrivateUnlocked: () -> Boolean = { false },
    /** Optional endpoint resolver (e.g. [EndpointRouter.currentHost]) selecting LAN vs Tailscale. */
    private val hostResolver: ((ServerConfig) -> String)? = null,
    /** Invoked when a Zero-MITM `proof_v2` bootstrap upgrades a v1 pairing to pinned TLS 1.3. */
    private val onSpkiUpgraded: ((String) -> Unit)? = null,
) {
    /** Shared base OkHttpClient (unpinned fallback / tests). */
    val httpClient: OkHttpClient get() = client

    private val jsonType = "application/json; charset=utf-8".toMediaType()
    private val binaryType = "application/octet-stream".toMediaType()
    private val pngType = "image/png".toMediaType()
    private val jpegType = "image/jpeg".toMediaType()

    private class ClientBundle(val spki: String?, val base: OkHttpClient) {
        val quick: OkHttpClient = base.newBuilder()
            .connectTimeout(2, TimeUnit.SECONDS)
            .readTimeout(2, TimeUnit.SECONDS)
            .build()
        val verify: OkHttpClient = base.newBuilder()
            .connectTimeout(2, TimeUnit.SECONDS)
            .readTimeout(2, TimeUnit.SECONDS)
            .followRedirects(false)
            .build()
        val slow30s: OkHttpClient = base.newBuilder()
            .readTimeout(30, TimeUnit.SECONDS)
            .build()
        val slow90s: OkHttpClient = base.newBuilder()
            .readTimeout(90, TimeUnit.SECONDS)
            .build()
        val slow1m: OkHttpClient = base.newBuilder()
            .readTimeout(1, TimeUnit.MINUTES)
            .build()
        val slow2m: OkHttpClient = base.newBuilder()
            .readTimeout(2, TimeUnit.MINUTES)
            .build()
        val slow10m: OkHttpClient = base.newBuilder()
            .readTimeout(10, TimeUnit.MINUTES)
            .build()
        val upload: OkHttpClient = base.newBuilder()
            .writeTimeout(10, TimeUnit.MINUTES)
            .readTimeout(2, TimeUnit.MINUTES)
            .build()
        val sse: OkHttpClient = base.newBuilder()
            .readTimeout(0, TimeUnit.MILLISECONDS)
            .build()
    }

    private val plainBundle = ClientBundle(null, client)
    private val pinnedCache = AtomicReference<ClientBundle?>(null)

    private fun bundleFor(cfg: ServerConfig): ClientBundle {
        val pin = cfg.spkiSha256?.trim()?.takeIf { it.isNotEmpty() } ?: return plainBundle
        val existing = pinnedCache.get()
        if (existing != null && existing.spki == pin) return existing
        val expectedBytes = SpkiPin.decodeBase64Url(pin)
            ?: throw SecurityException("Invalid SPKI SHA-256 pin")
        val pinnedBase = buildPinnedClient(client, expectedBytes)
        return ClientBundle(pin, pinnedBase).also { pinnedCache.set(it) }
    }

    /**
     * Returns the shared OkHttpClient configured for [cfg] — SPKI-pinned TLS 1.3 when
     * `cfg.spkiSha256 != null`, or the plain HTTP client for MockWebServer / legacy v1 fallback.
     * Used by REST, `uploadInPieces`, `okhttp-sse`, Coil, and Media3 `OkHttpDataSource`.
     */
    fun httpClientFor(cfg: ServerConfig): OkHttpClient = bundleFor(cfg).base

    private fun resolvedHost(cfg: ServerConfig, hostOverride: String? = null): String =
        hostOverride?.trim()?.takeIf { it.isNotEmpty() }
            ?: hostResolver?.invoke(cfg)?.trim()?.takeIf { it.isNotEmpty() }
            ?: cfg.activeHost()

    private fun baseUrl(cfg: ServerConfig, hostOverride: String? = null): String =
        cfg.baseUrlFor(resolvedHost(cfg, hostOverride))

    private fun requireLan(cfg: ServerConfig, hostOverride: String? = null) {
        if (!cfg.isPaired) throw IOException("Not paired with a Windows PC yet")
        val host = resolvedHost(cfg, hostOverride)
        if (!LanGuard.isPrivateLanHost(host)) {
            throw SecurityException("Refusing to send credentials to non-LAN host: $host")
        }
    }

    private fun authedRequest(
        cfg: ServerConfig,
        path: String,
        includePrivate: Boolean = false,
        hostOverride: String? = null,
    ): Request.Builder {
        requireLan(cfg, hostOverride)
        return Request.Builder()
            .url("${baseUrl(cfg, hostOverride)}$path")
            .header("Authorization", "Bearer ${cfg.token}")
            .apply {
                if (phoneId.isNotEmpty()) header(PHONE_HEADER, phoneId)
                if (includePrivate) header(PRIVATE_HEADER, "1")
            }
    }

    /** For players and picture loaders, which make their own requests. */
    fun headers(cfg: ServerConfig, includePrivate: Boolean = isPrivateUnlocked()): Map<String, String> {
        requireLan(cfg)
        return buildMap {
            put("Authorization", "Bearer ${cfg.token}")
            put(PHONE_HEADER, phoneId)
            if (includePrivate) put(PRIVATE_HEADER, "1")
        }
    }

    /**
     * Stopping the coroutine ends the connection too: the next try then has the file to itself,
     * instead of sharing it with one that still waits for the network.
     */
    private suspend fun <T> OkHttpClient.answer(req: Request, read: suspend (Response) -> T): T = coroutineScope {
        val call = newCall(req)
        val stopper = launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                awaitCancellation()
            } finally {
                call.cancel()
            }
        }
        try {
            call.execute().use { read(it) }
        } catch (e: IOException) {
            ensureActive()
            throw e
        } finally {
            stopper.cancel()
        }
    }

    /**
     * Executes an HTTP call with automatic Zero-MITM `proof_v2` TLS pin upgrade when an unpinned
     * v1 client receives HTTP `426 Upgrade Required`.
     */
    private suspend fun <T> executeWithUpgrade(
        cfg: ServerConfig,
        selectClient: (ClientBundle) -> OkHttpClient,
        buildReq: (ServerConfig) -> Request,
        onUpgraded: (ServerConfig) -> Unit = {},
        read: suspend (Response) -> T,
    ): T {
        val firstClient = selectClient(bundleFor(cfg))
        val firstReq = buildReq(cfg)
        var needUpgrade = false
        val firstResult = firstClient.answer(firstReq) { resp ->
            if (resp.code == 426 && cfg.spkiSha256.isNullOrBlank()) {
                needUpgrade = true
                null
            } else {
                read(resp)
            }
        }
        if (!needUpgrade) {
            @Suppress("UNCHECKED_CAST")
            return firstResult as T
        }
        val pin = bootstrapSpkiPin(cfg)
            ?: throw PcException(426, "Server requires TLS 1.3 and SPKI pin verification failed")
        onSpkiUpgraded?.invoke(pin)
        val upgraded = cfg.copy(spkiSha256 = pin)
        onUpgraded(upgraded)
        return selectClient(bundleFor(upgraded)).answer(buildReq(upgraded), read)
    }

    private fun libraryPath(key: String, part: String): String = when {
        part == "source" && key.startsWith(LibraryItem.CUBICULUM_KEY_PREFIX) ->
            "/api/v1/library/$key/source"
        key.startsWith(LibraryItem.CUBICULUM_KEY_PREFIX) ->
            "/api/v1/cubiculum/works/${key.removePrefix(LibraryItem.CUBICULUM_KEY_PREFIX)}/$part"
        key.startsWith(LibraryItem.FILM_DRAFT_KEY_PREFIX) ->
            "/api/v1/cubiculum/films/${key.removePrefix(LibraryItem.FILM_DRAFT_KEY_PREFIX)}/draft"
        else -> "/api/v1/library/$key/$part"
    }

    /** Active base URL (`http(s)://<active-host>:<port>`) using the configured endpoint resolver. */
    fun activeBaseUrl(cfg: ServerConfig): String = baseUrl(cfg)

    /** Queue item thumbnail URL routed via the active LAN or Tailscale endpoint. */
    fun thumbnailUrl(cfg: ServerConfig, itemId: Long): String =
        "${baseUrl(cfg)}/api/v1/items/$itemId/thumbnail"

    fun libraryUrl(cfg: ServerConfig, key: String, part: String): String =
        "${baseUrl(cfg)}${libraryPath(key, part)}"

    fun libraryFileUrl(cfg: ServerConfig, key: String): String = libraryUrl(cfg, key, "file")

    fun libraryThumbUrl(cfg: ServerConfig, key: String): String = libraryUrl(cfg, key, "thumbnail")

    fun librarySourceUrl(cfg: ServerConfig, key: String): String = libraryUrl(cfg, key, "source")

    fun filmDraftUrl(cfg: ServerConfig, filmId: String): String =
        "${baseUrl(cfg)}/api/v1/cubiculum/films/$filmId/draft"

    suspend fun ping(cfg: ServerConfig, hostOverride: String? = null): Boolean = withContext(Dispatchers.IO) {
        val host = resolvedHost(cfg, hostOverride)
        if (!cfg.isPaired || !LanGuard.isPrivateLanHost(host)) return@withContext false
        try {
            val req = Request.Builder().url("${cfg.baseUrlFor(host)}/api/v1/ping").get().build()
            bundleFor(cfg).quick.answer(req) { resp ->
                if (resp.code == 426 && cfg.spkiSha256.isNullOrBlank()) {
                    val pin = bootstrapSpkiPin(cfg, host)
                    if (pin != null) {
                        onSpkiUpgraded?.invoke(pin)
                        return@answer true
                    }
                    return@answer false
                }
                resp.isSuccessful
            }
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            // If an unpinned v1 client hits a TLS-only server, attempt Zero-MITM proof_v2 bootstrap.
            if (cfg.spkiSha256.isNullOrBlank()) {
                val pin = bootstrapSpkiPin(cfg, host)
                if (pin != null) {
                    onSpkiUpgraded?.invoke(pin)
                    return@withContext true
                }
            }
            false
        }
    }

    /**
     * Probes a specific [host] for [EndpointRouter], returning reported `endpoints` from
     * `/api/v1/health` on success or classifying immediate LAN failures (ENETUNREACH / SPKI mismatch).
     */
    internal suspend fun probeEndpoint(cfg: ServerConfig, host: String): EndpointRouter.ProbeResult =
        withContext(Dispatchers.IO) {
            if (!cfg.isPaired || !LanGuard.isPrivateLanHost(host)) return@withContext EndpointRouter.ProbeResult.ImmediateFailure
            try {
                val req = authedRequest(cfg, "/api/v1/health", hostOverride = host).get().build()
                bundleFor(cfg).quick.answer(req) { resp ->
                    if (resp.code == 426 && cfg.spkiSha256.isNullOrBlank()) {
                        val pin = bootstrapSpkiPin(cfg, host)
                        if (pin != null) {
                            onSpkiUpgraded?.invoke(pin)
                            val upgraded = cfg.copy(spkiSha256 = pin)
                            val retryReq = authedRequest(upgraded, "/api/v1/health", hostOverride = host).get().build()
                            return@answer bundleFor(upgraded).quick.answer(retryReq) { r2 ->
                                if (r2.isSuccessful) {
                                    val h = parseHealth(JSONObject(r2.body?.string().orEmpty()))
                                    EndpointRouter.ProbeResult.Reachable(h.endpoints?.lan, h.endpoints?.tailscale)
                                } else {
                                    EndpointRouter.ProbeResult.Failed
                                }
                            }
                        }
                        return@answer EndpointRouter.ProbeResult.ImmediateFailure
                    }
                    if (!resp.isSuccessful) return@answer EndpointRouter.ProbeResult.Failed
                    val h = runCatching { parseHealth(JSONObject(resp.body?.string().orEmpty())) }.getOrNull()
                    EndpointRouter.ProbeResult.Reachable(h?.endpoints?.lan, h?.endpoints?.tailscale)
                }
            } catch (e: CancellationException) {
                throw e
            } catch (t: Throwable) {
                if (cfg.spkiSha256.isNullOrBlank() && t is IOException) {
                    val pin = bootstrapSpkiPin(cfg, host)
                    if (pin != null) {
                        onSpkiUpgraded?.invoke(pin)
                        return@withContext probeEndpoint(cfg.copy(spkiSha256 = pin), host)
                    }
                }
                if (EndpointRouter.isImmediateLanFailure(t)) {
                    EndpointRouter.ProbeResult.ImmediateFailure
                } else {
                    EndpointRouter.ProbeResult.Failed
                }
            }
        }

    /**
     * Zero-MITM `proof_v2` TLS SPKI pin bootstrap for existing v1 pairings.
     *
     * Opens a temporary TLS connection WITHOUT sending `Authorization: Bearer`, captures the leaf
     * certificate's `candidateSpki`, requests `GET /api/v1/verify?nonce=<random32Hex>`, and checks
     * `proof_v2 == HMAC_SHA256(token, "upscaler-pc-v2:" + nonce + ":" + candidateSpki)`.
     * Returns the verified base64url SPKI pin ONLY on cryptographic match.
     */
    suspend fun bootstrapSpkiPin(
        cfg: ServerConfig,
        targetHost: String = resolvedHost(cfg),
    ): String? = withContext(Dispatchers.IO) {
        if (!cfg.isPaired || !LanGuard.isPrivateLanHost(targetHost)) return@withContext null
        val captureTm = SpkiCaptureTrustManager()
        val sslContext = createTlsContext(captureTm)
        val bootstrapClient = client.newBuilder()
            .connectTimeout(2, TimeUnit.SECONDS)
            .readTimeout(2, TimeUnit.SECONDS)
            .followRedirects(false)
            .sslSocketFactory(sslContext.socketFactory, captureTm)
            .connectionSpecs(listOf(TLS_CONNECTION_SPEC))
            .hostnameVerifier { host, _ -> LanGuard.isPrivateLanHost(host) }
            .build()
        val nonce = IdentityProof.nonce()
        val req = Request.Builder()
            .url("https://${targetHost.trim()}:${cfg.port}/api/v1/verify?nonce=$nonce")
            .get()
            .build()
        try {
            bootstrapClient.answer(req) { resp ->
                if (!resp.isSuccessful) return@answer null
                val candidateSpki = captureTm.capturedSpki()?.takeIf { SpkiPin.isValidBase64Url(it) }
                    ?: return@answer null
                val body = resp.body?.string().orEmpty()
                val proofV2 = JSONObject(body).optString("proof_v2", "")
                if (proofV2.isEmpty()) return@answer null
                val expected = IdentityProof.ofV2(cfg.token, nonce, candidateSpki)
                val match = MessageDigest.isEqual(
                    proofV2.lowercase().toByteArray(Charsets.UTF_8),
                    expected.lowercase().toByteArray(Charsets.UTF_8),
                )
                if (match) candidateSpki else null
            }
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            null
        }
    }

    /** Whether the server at [cfg]'s address knows [cfg]'s token. The token itself isn't sent. */
    suspend fun isPairedPc(cfg: ServerConfig, hostOverride: String? = null): Boolean = withContext(Dispatchers.IO) {
        val host = resolvedHost(cfg, hostOverride)
        if (!cfg.isPaired || !LanGuard.isPrivateLanHost(host)) return@withContext false
        val nonce = IdentityProof.nonce()
        try {
            val req = Request.Builder().url("${cfg.baseUrlFor(host)}/api/v1/verify?nonce=$nonce").get().build()
            bundleFor(cfg).verify.answer(req) { resp ->
                if (resp.code == 426 && cfg.spkiSha256.isNullOrBlank()) {
                    val pin = bootstrapSpkiPin(cfg, host)
                    if (pin != null) {
                        onSpkiUpgraded?.invoke(pin)
                        return@answer true
                    }
                    return@answer false
                }
                if (!resp.isSuccessful) return@answer false
                val o = JSONObject(resp.body?.string().orEmpty())
                val pin = cfg.spkiSha256
                if (!pin.isNullOrBlank()) {
                    val v2 = o.optString("proof_v2", "")
                    if (v2.isNotEmpty()) {
                        return@answer MessageDigest.isEqual(
                            v2.lowercase().toByteArray(Charsets.UTF_8),
                            IdentityProof.ofV2(cfg.token, nonce, pin).lowercase().toByteArray(Charsets.UTF_8),
                        )
                    }
                }
                val v1 = o.optString("proof", "")
                v1.isNotEmpty() && MessageDigest.isEqual(
                    v1.lowercase().toByteArray(Charsets.UTF_8),
                    IdentityProof.of(cfg.token, nonce).lowercase().toByteArray(Charsets.UTF_8),
                )
            }
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            false
        }
    }

    suspend fun health(cfg: ServerConfig): PcHealth = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/health").get().build() },
            read = { resp -> parseHealth(JSONObject(requireOkBody(resp))) },
        )
    }

    suspend fun linkInfo(cfg: ServerConfig, url: String): LinkInfo = withContext(Dispatchers.IO) {
        val payload = JSONObject().put("url", url).toString()
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.slow30s },
            buildReq = { c -> authedRequest(c, "/api/v1/info").post(payload.toRequestBody(jsonType)).build() },
            read = { resp -> parseLinkInfo(JSONObject(requireOkBody(resp))) },
        )
    }

    suspend fun items(cfg: ServerConfig): List<PcQueueItem> = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/items").get().build() },
            read = { resp ->
                val arr = JSONObject(requireOkBody(resp)).optJSONArray("items") ?: JSONArray()
                parseItems(arr)
            },
        )
    }

    suspend fun ingestLink(
        cfg: ServerConfig,
        url: String,
        mode: IngestMode,
        key: String = "",
        wish: Wish = Wish(),
        presetId: String? = null,
    ): PcQueueItem =
        withContext(Dispatchers.IO) {
            val payload = JSONObject()
                .put("url", url)
                .put("mode", mode.wire)
                .put(wish)
                .apply {
                    presetId?.trim()?.takeIf { it.isNotEmpty() }?.let { put("preset", it) }
                }
                .toString()
            executeWithUpgrade(
                cfg = cfg,
                selectClient = { it.base },
                buildReq = { c ->
                    authedRequest(c, "/api/v1/ingest/link")
                        .apply { if (key.isNotEmpty()) header(KEY_HEADER, key) }
                        .post(payload.toRequestBody(jsonType))
                        .build()
                },
                read = { resp -> parseItem(JSONObject(requireOkBody(resp))) },
            )
        }

    /** Part of a file, streamed without loading it into memory. */
    private inner class FilePart(val open: () -> FileInputStream, val from: Long, val length: Long, val onProgress: (at: Long) -> Unit) : RequestBody() {
        override fun contentType() = binaryType
        override fun contentLength() = length
        override fun writeTo(sink: BufferedSink) {
            open().use { input ->
                input.channel.position(from)
                val buf = ByteArray(64 * 1024)
                var sent = 0L
                while (sent < length) {
                    val n = input.read(buf, 0, minOf(buf.size.toLong(), length - sent).toInt())
                    if (n <= 0) break
                    sink.write(buf, 0, n)
                    sent += n
                    onProgress(from + sent)
                }
                sink.flush()
            }
        }
    }

    /**
     * Shared resumable chunked upload loop used by all file uploads and Create photo uploads.
     * Invokes [beforeEachPiece] before every 64 MiB chunk so callers can verify Wi-Fi metering.
     */
    private suspend fun <T> uploadInPieces(
        cfg: ServerConfig,
        total: Long,
        startOffset: Long,
        beforeEachPiece: () -> Unit = {},
        onConfigUpgraded: (ServerConfig) -> Unit = {},
        buildRequest: (cfg: ServerConfig, from: Long, length: Long, total: Long) -> Request,
        onAccepted: (Response) -> T,
    ): T {
        var activeCfg = cfg
        var at = startOffset
        var corrected = 0
        var result: T? = null
        var done = false
        while (!done) {
            beforeEachPiece()
            // More than there is can't be this file.
            if (at > total) at = 0
            val offset = at
            val len = minOf(pieceBytes, total - offset)
            executeWithUpgrade(
                cfg = activeCfg,
                selectClient = { it.upload },
                buildReq = { c -> buildRequest(c, offset, len, total) },
                onUpgraded = { upgraded ->
                    activeCfg = upgraded
                    onConfigUpgraded(upgraded)
                },
                read = { resp ->
                    if (resp.code == 202) {
                        result = onAccepted(resp)
                        done = true
                        return@executeWithUpgrade
                    }
                    val text = resp.body?.string().orEmpty()
                    val next = runCatching { JSONObject(text).getLong("offset") }.getOrNull()
                    // The PC knows best where to go on, but it has to get somewhere.
                    if (next == null || !(resp.code == 200 && next > offset) && !(resp.code == 409 && corrected++ < 3)) {
                        throw refusal(resp.code, text)
                    }
                    at = next
                },
            )
        }
        @Suppress("UNCHECKED_CAST")
        return result as T
    }

    /**
     * Sends a staged file using resumable `/api/v1/ingest/piece` chunks.
     * When [resume] is true and [key] is non-empty, queries the PC for already-received bytes first.
     */
    suspend fun ingestFile(
        cfg: ServerConfig,
        file: File,
        filename: String,
        mode: IngestMode,
        key: String = "",
        wish: Wish = Wish(),
        resume: Boolean = false,
        onProgress: (sentBytes: Long, totalBytes: Long) -> Unit = { _, _ -> },
        beforeEachPiece: () -> Unit = {},
        presetId: String? = null,
        trimStartMs: Long? = null,
        trimEndMs: Long? = null,
    ): PcQueueItem = withContext(Dispatchers.IO) {
        var activeCfg = cfg
        val startAt = if (resume && key.isNotEmpty()) {
            arrivedOnPc(activeCfg, key) { activeCfg = it } ?: 0L
        } else {
            0L
        }
        val cleanFilename = sanitizeFilenameHeader(filename, "upload.bin")
        val cleanPreset = presetId?.trim()?.takeIf { it.isNotEmpty() }
            ?.let(::sanitizeHeaderValue)?.takeIf { it.isNotEmpty() }

        uploadInPieces(
            cfg = activeCfg,
            total = file.length(),
            startOffset = startAt,
            beforeEachPiece = beforeEachPiece,
            buildRequest = { c, from, len, tot ->
                authedRequest(c, "/api/v1/ingest/piece")
                    .header("X-Filename", cleanFilename)
                    .apply { if (key.isNotEmpty()) header(KEY_HEADER, key) }
                    .header("X-Mode", mode.wire)
                    .apply {
                        wish.style?.let { header("X-Style", it.wire) }
                        wish.size?.let { header("X-Size", it.wire) }
                        if (wish.oldPhoto) header("X-Old-Photo", "1")
                        if (wish.faces) header("X-Faces", "1")
                        cleanPreset?.let { header("X-Preset", it) }
                        trimStartMs?.takeIf { it >= 0L }?.let { header("X-Trim-Start-Ms", "$it") }
                        trimEndMs?.takeIf { it > 0L }?.let { header("X-Trim-End-Ms", "$it") }
                    }
                    .header("X-Offset", "$from")
                    .header("X-File-Size", "$tot")
                    // Hear about a refusal (too large, wrong token) before sending the file, not after.
                    .header("Expect", "100-continue")
                    .post(FilePart({ FileInputStream(file) }, from, len) { onProgress(it, tot) })
                    .build()
            },
            onAccepted = { resp -> parseItem(JSONObject(requireOkBody(resp))) },
        )
    }

    /** Asks for a creation. Any [photo] is sent first (resumable), followed by optional [mask] and [refs]. */
    suspend fun make(
        cfg: ServerConfig,
        key: String,
        request: String,
        photo: File? = null,
        filename: String = "",
        onProgress: (sentBytes: Long, totalBytes: Long) -> Unit = { _, _ -> },
        mask: File? = null,
        refs: List<File> = emptyList(),
        beforeEachPiece: () -> Unit = {},
        sourceWorkId: String? = null,
        filmSpotJson: String? = null,
    ): PcQueueItem = withContext(Dispatchers.IO) {
        var activeCfg = cfg
        if (photo != null) {
            activeCfg = sendPhoto(activeCfg, key, photo, filename, onProgress, beforeEachPiece)
        }
        if (mask != null) {
            activeCfg = sendMaskInternal(activeCfg, key, mask)
        }
        refs.take(4).forEachIndexed { idx, refFile ->
            activeCfg = sendRefPhotoInternal(activeCfg, key, idx, refFile, refFile.name.ifBlank { "ref_$idx.jpg" })
        }
        val payload = mergeMakeMetadata(request, sourceWorkId, filmSpotJson)
        executeWithUpgrade(
            cfg = activeCfg,
            selectClient = { it.base },
            buildReq = { c ->
                authedRequest(c, "/api/v1/make", includePrivate = isPrivateUnlocked())
                    .header(KEY_HEADER, key)
                    .post(payload.toRequestBody(jsonType))
                    .build()
            },
            read = { parseItem(JSONObject(requireOkBody(it))) },
        )
    }

    /**
     * Requests a SAM 3.1 tap-to-mask segmentation PNG (`POST /api/v1/make/auto-mask`).
     * Uses [sourceWorkId] (zero photo upload) when set, otherwise uploads [previewJpeg] (`<= 1024px`).
     * Throws [PcException] with `code == 409` if the PC GPU is currently busy.
     */
    suspend fun autoMask(
        cfg: ServerConfig,
        x: Float,
        y: Float,
        sourceWorkId: String? = null,
        previewJpeg: ByteArray? = null,
        includePrivate: Boolean = isPrivateUnlocked(),
    ): ByteArray = withContext(Dispatchers.IO) {
        val nx = x.coerceIn(0f, 1f)
        val ny = y.coerceIn(0f, 1f)
        val cleanWorkId = sourceWorkId?.trim()?.takeIf { it.isNotEmpty() }
        val jpeg = if (cleanWorkId == null) {
            requireNotNull(previewJpeg) { "Preview JPEG required when sourceWorkId is null" }
        } else {
            null
        }
        val jsonPayload = if (cleanWorkId != null) {
            JSONObject()
                .put("point", JSONArray().put(nx.toDouble()).put(ny.toDouble()))
                .put("source_work_id", cleanWorkId)
                .toString()
        } else {
            null
        }
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.slow30s },
            buildReq = { c ->
                if (jsonPayload != null) {
                    authedRequest(c, "/api/v1/make/auto-mask", includePrivate = includePrivate)
                        .post(jsonPayload.toRequestBody(jsonType))
                        .build()
                } else {
                    authedRequest(c, "/api/v1/make/auto-mask", includePrivate = includePrivate)
                        .header("X-Point", "$nx,$ny")
                        .post(jpeg!!.toRequestBody(jpegType))
                        .build()
                }
            },
            read = { resp ->
                if (!resp.isSuccessful) {
                    throw refusal(resp.code, resp.body?.string().orEmpty())
                }
                resp.body?.bytes() ?: throw IOException("Empty auto-mask response")
            },
        )
    }

    /** Uploads an inpainting mask PNG for a pending [make] edit request. */
    suspend fun sendMask(
        cfg: ServerConfig,
        phoneKey: String,
        maskFile: File,
    ) = withContext(Dispatchers.IO) {
        sendMaskInternal(cfg, phoneKey, maskFile)
        Unit
    }

    private suspend fun sendMaskInternal(
        cfg: ServerConfig,
        phoneKey: String,
        maskFile: File,
    ): ServerConfig {
        var activeCfg = cfg
        executeWithUpgrade(
            cfg = activeCfg,
            selectClient = { it.upload },
            buildReq = { c ->
                authedRequest(c, "/api/v1/make/mask")
                    .header(KEY_HEADER, phoneKey)
                    .header("X-File-Name", "mask.png")
                    .header("X-Filename", "mask.png")
                    .post(maskFile.asRequestBody(pngType))
                    .build()
            },
            onUpgraded = { activeCfg = it },
            read = { requireOkBody(it) },
        )
        return activeCfg
    }

    /** Uploads one staged reference photo (`0..3`) for a pending [make] request. */
    suspend fun sendRefPhoto(
        cfg: ServerConfig,
        itemKey: String,
        index: Int,
        file: File,
        fileName: String = file.name.ifBlank { "ref_$index.jpg" },
    ) = withContext(Dispatchers.IO) {
        sendRefPhotoInternal(cfg, itemKey, index, file, fileName)
        Unit
    }

    private suspend fun sendRefPhotoInternal(
        cfg: ServerConfig,
        itemKey: String,
        index: Int,
        file: File,
        fileName: String,
    ): ServerConfig {
        require(index in 0..3) { "Reference index must be in 0..3, got $index" }
        val cleanName = sanitizeFilenameHeader(fileName, "ref_$index.jpg")
        var activeCfg = cfg
        executeWithUpgrade(
            cfg = activeCfg,
            selectClient = { it.upload },
            buildReq = { c ->
                authedRequest(c, "/api/v1/make/ref")
                    .header(KEY_HEADER, itemKey)
                    .header("X-Ref-Index", "$index")
                    .header("X-File-Name", cleanName)
                    .header("X-Filename", cleanName)
                    .post(file.asRequestBody(binaryType))
                    .build()
            },
            onUpgraded = { activeCfg = it },
            read = { requireOkBody(it) },
        )
        return activeCfg
    }

    private suspend fun sendPhoto(
        cfg: ServerConfig,
        key: String,
        photo: File,
        filename: String,
        onProgress: (Long, Long) -> Unit,
        beforeEachPiece: () -> Unit = {},
    ): ServerConfig {
        var activeCfg = cfg
        val startAt = arrivedOnPc(activeCfg, key) { activeCfg = it } ?: 0L
        val cleanFilename = sanitizeFilenameHeader(filename, "photo.jpg")
        uploadInPieces(
            cfg = activeCfg,
            total = photo.length(),
            startOffset = startAt,
            beforeEachPiece = beforeEachPiece,
            onConfigUpgraded = { activeCfg = it },
            buildRequest = { c, from, len, tot ->
                authedRequest(c, "/api/v1/make/photo")
                    .header("X-Filename", cleanFilename)
                    .header(KEY_HEADER, key)
                    .header("X-Offset", "$from")
                    .header("X-File-Size", "$tot")
                    .header("Expect", "100-continue")
                    .post(FilePart({ FileInputStream(photo) }, from, len) { onProgress(it, tot) })
                    .build()
            },
            onAccepted = { Unit },
        )
        return activeCfg
    }

    /**
     * Copies a picture or video of this phone to the PC's backup, going on where an earlier try
     * stopped. [sum] is its SHA-256, by which the PC knows whether it has it, and checks it.
     */
    suspend fun backUp(
        cfg: ServerConfig,
        sum: String,
        size: Long,
        name: String,
        month: String,
        takenMs: Long,
        open: () -> FileInputStream,
        beforeEachPiece: () -> Unit = {},
        onProgress: (sentBytes: Long, totalBytes: Long) -> Unit = { _, _ -> },
    ) = withContext(Dispatchers.IO) {
        var activeCfg = cfg
        fun request(c: ServerConfig) = authedRequest(c, "/api/v1/backup/piece").header("X-Checksum", sum)
        val startAt = executeWithUpgrade(
            cfg = activeCfg,
            selectClient = { it.base },
            buildReq = { c -> request(c).get().build() },
            onUpgraded = { activeCfg = it },
            read = { resp ->
                val o = JSONObject(requireOkBody(resp))
                if (o.optBoolean("done")) null else o.getLong("offset")
            },
        ) ?: return@withContext
        // Every letter of the name arrives; a header only takes plain ones.
        val wireName = URLEncoder.encode(name, "UTF-8").replace("+", "%20")
        uploadInPieces(
            cfg = activeCfg,
            total = size,
            startOffset = startAt,
            beforeEachPiece = beforeEachPiece,
            buildRequest = { c, from, len, tot ->
                request(c)
                    .header("X-Name", wireName)
                    .header("X-Month", month)
                    .header("X-Taken-Ms", "$takenMs")
                    .header("X-Offset", "$from")
                    .header("X-File-Size", "$tot")
                    .header("Expect", "100-continue")
                    .post(FilePart(open, from, len) { onProgress(it, tot) })
                    .build()
            },
            onAccepted = { Unit },
        )
    }

    /** How much of an item the PC has from an earlier try; null if it can't go on from there. */
    private suspend fun arrivedOnPc(
        cfg: ServerConfig,
        key: String,
        onConfigUpgraded: (ServerConfig) -> Unit = {},
    ): Long? = executeWithUpgrade(
        cfg = cfg,
        selectClient = { it.base },
        buildReq = { c -> authedRequest(c, "/api/v1/ingest/piece").header(KEY_HEADER, key).get().build() },
        onUpgraded = onConfigUpgraded,
        read = { resp -> if (resp.code == 404) null else JSONObject(requireOkBody(resp)).getLong("offset") },
    )

    /** Registers this phone's UnifiedPush WebPush endpoint + RFC 8291 keys with Officina. */
    suspend fun registerPush(
        cfg: ServerConfig,
        endpoint: String,
        p256dh: String,
        auth: String,
    ) = withContext(Dispatchers.IO) {
        val payload = JSONObject()
            .put("endpoint", endpoint)
            .put("p256dh", p256dh)
            .put("auth", auth)
            .toString()
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/push/register").post(payload.toRequestBody(jsonType)).build() },
            read = { requireOkBody(it) },
        )
        Unit
    }

    /** Removes this phone's UnifiedPush registration from Officina. */
    suspend fun unregisterPush(cfg: ServerConfig) = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/push/register").delete().build() },
            read = { it.code },
        )
        Unit
    }

    /** The PC answered with an error. */
    class PcException(val code: Int, message: String) : IOException(message) {
        /** It would say the same to the same item again. */
        val isFinal: Boolean get() = code == 400 || code == 413 || code == 415 || code == 422

        /** It doesn't know this phone's token (any more). */
        val isPairingRefused: Boolean get() = code == 401

        /** Private Cubiculum dual-vault is locked on phone or PC (HTTP 403). */
        val isPrivateLocked: Boolean get() = code == 403
    }

    /** The PC runs a version from before phone checks. */
    class PcTooOldException : IOException("Officina on the PC is too old")

    suspend fun sendReport(cfg: ServerConfig, json: String) = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/diagnostics").post(json.toRequestBody(jsonType)).build() },
            read = { resp ->
                if (resp.code == 404) throw PcTooOldException()
                requireOkBody(resp)
            },
        )
        Unit
    }

    suspend fun startItem(cfg: ServerConfig, id: Long) = postSimple(cfg, "/api/v1/items/$id/start")
    suspend fun startAll(cfg: ServerConfig) = postSimple(cfg, "/api/v1/items/start-all")
    suspend fun cancelItem(cfg: ServerConfig, id: Long) = postSimple(cfg, "/api/v1/items/$id/cancel")

    /** Stops the item this phone sent as [key]. One that isn't in the queue any more has ended by itself. */
    suspend fun cancelByKey(cfg: ServerConfig, key: String) {
        items(cfg).firstOrNull { it.key == key }?.let { cancelItem(cfg, it.id) }
    }

    /** The upload [key] was cancelled: the PC drops what it has of it, or stops it if it got all of it just before. */
    suspend fun dropUpload(cfg: ServerConfig, key: String) = withContext(Dispatchers.IO) {
        var activeCfg = cfg
        // An older PC doesn't know this, and drops it by itself after three days.
        executeWithUpgrade(
            cfg = activeCfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/ingest/piece").header(KEY_HEADER, key).delete().build() },
            onUpgraded = { activeCfg = it },
            read = { it.code },
        )
        cancelByKey(activeCfg, key)
    }

    suspend fun retryItem(cfg: ServerConfig, id: Long) = postSimple(cfg, "/api/v1/items/$id/retry")

    suspend fun removeItem(cfg: ServerConfig, id: Long) = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/items/$id").delete().build() },
            read = { requireOkBody(it) },
        )
        Unit
    }

    suspend fun updateYtdlp(cfg: ServerConfig): String = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.slow90s },
            buildReq = { c ->
                authedRequest(c, "/api/v1/ytdlp/update")
                    .post("{}".toRequestBody(jsonType))
                    .build()
            },
            read = { resp -> JSONObject(requireOkBody(resp)).optString("message", "Updated") },
        )
    }

    suspend fun downloadOutput(
        cfg: ServerConfig,
        id: Long,
        to: Arriving,
        onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
    ) = download(cfg, "/api/v1/items/$id/output", to, onProgress)

    suspend fun library(cfg: ServerConfig): List<LibraryItem> = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/library").get().build() },
            read = { resp ->
                val arr = JSONObject(requireOkBody(resp)).optJSONArray("items") ?: JSONArray()
                (0 until arr.length()).map { parseLibraryItem(arr.getJSONObject(it)) }
            },
        )
    }

    /** Fetches named processing presets (`GET /api/v1/presets`) for offline caching. */
    suspend fun presets(cfg: ServerConfig): List<PresetSummary> = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/presets").get().build() },
            read = { resp -> parsePresets(JSONObject(requireOkBody(resp))) },
        )
    }

    /** Lists Cubiculum films and locked private film count (`GET /api/v1/cubiculum/films`). */
    suspend fun cubiculumFilmList(
        cfg: ServerConfig,
        includePrivate: Boolean = isPrivateUnlocked(),
    ): FilmListResponse = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/cubiculum/films", includePrivate = includePrivate).get().build() },
            read = { resp -> parseFilmList(JSONObject(requireOkBody(resp))) },
        )
    }

    /** Lists Cubiculum films (`GET /api/v1/cubiculum/films`), forwarding private header when unlocked. */
    suspend fun cubiculumFilms(
        cfg: ServerConfig,
        includePrivate: Boolean = isPrivateUnlocked(),
    ): List<FilmSummary> = cubiculumFilmList(cfg, includePrivate).films

    /** Fetches detailed shot status for one Cubiculum film (`GET /api/v1/cubiculum/films/{id}`). */
    suspend fun cubiculumFilm(
        cfg: ServerConfig,
        filmId: String,
        includePrivate: Boolean = isPrivateUnlocked(),
    ): FilmDetail = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/cubiculum/films/$filmId", includePrivate = includePrivate).get().build() },
            read = { resp -> parseFilmDetail(JSONObject(requireOkBody(resp))) },
        )
    }

    suspend fun approveFilmShot(
        cfg: ServerConfig,
        filmId: String,
        shotId: String,
        includePrivate: Boolean = isPrivateUnlocked(),
    ) = postFilmAction(cfg, "/api/v1/cubiculum/films/$filmId/shots/$shotId/approve", includePrivate)

    suspend fun rerollFilmShotStill(
        cfg: ServerConfig,
        filmId: String,
        shotId: String,
        includePrivate: Boolean = isPrivateUnlocked(),
    ) = postFilmAction(cfg, "/api/v1/cubiculum/films/$filmId/shots/$shotId/reroll-still", includePrivate)

    suspend fun renderFilmShotClip(
        cfg: ServerConfig,
        filmId: String,
        shotId: String,
        includePrivate: Boolean = isPrivateUnlocked(),
    ) = postFilmAction(cfg, "/api/v1/cubiculum/films/$filmId/shots/$shotId/render-clip", includePrivate)

    /** Queues remake jobs for all outdated shots in [filmId] (`POST /api/v1/cubiculum/films/{id}/remake-outdated`). */
    suspend fun remakeFilmOutdated(
        cfg: ServerConfig,
        filmId: String,
        includePrivate: Boolean = isPrivateUnlocked(),
    ): Int = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c ->
                authedRequest(c, "/api/v1/cubiculum/films/$filmId/remake-outdated", includePrivate = includePrivate)
                    .post("{}".toRequestBody(jsonType))
                    .build()
            },
            read = { resp ->
                val o = runCatching { JSONObject(requireOkBody(resp)) }.getOrNull()
                o?.optJSONArray("items")?.length()
                    ?: o?.optInt("queued", o.optInt("remade", o.optInt("count", 0)))
                    ?: 0
            },
        )
    }

    /** Triggers draft assembly for [filmId] (`POST /api/v1/cubiculum/films/{id}/draft`). */
    suspend fun buildFilmDraft(
        cfg: ServerConfig,
        filmId: String,
        includePrivate: Boolean = isPrivateUnlocked(),
    ) = postFilmAction(cfg, "/api/v1/cubiculum/films/$filmId/draft", includePrivate)

    private suspend fun postFilmAction(cfg: ServerConfig, path: String, includePrivate: Boolean) =
        withContext(Dispatchers.IO) {
            executeWithUpgrade(
                cfg = cfg,
                selectClient = { it.slow30s },
                buildReq = { c ->
                    authedRequest(c, path, includePrivate = includePrivate)
                        .post("{}".toRequestBody(jsonType))
                        .build()
                },
                read = { requireOkBody(it) },
            )
            Unit
        }

    /** Probes whether a library or Cubiculum item has a pre-upscale source available for Before|After compare. */
    suspend fun probeLibrarySource(
        cfg: ServerConfig,
        key: String,
        includePrivate: Boolean = isPrivateUnlocked(),
    ): Boolean = withContext(Dispatchers.IO) {
        if (key.startsWith(LibraryItem.FILM_DRAFT_KEY_PREFIX)) {
            return@withContext false
        }
        val sendPrivate = includePrivate && key.startsWith(LibraryItem.CUBICULUM_KEY_PREFIX)
        try {
            executeWithUpgrade(
                cfg = cfg,
                selectClient = { it.quick },
                buildReq = { c ->
                    authedRequest(c, libraryPath(key, "source"), includePrivate = sendPrivate)
                        .header("Range", "bytes=0-0")
                        .get()
                        .build()
                },
                read = { resp -> resp.isSuccessful },
            )
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            false
        }
    }

    /** Downloads a library or Cubiculum item's pre-upscale original via `GET /api/v1/library/{key}/source`. */
    suspend fun downloadLibrarySource(
        cfg: ServerConfig,
        key: String,
        to: Arriving,
        onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
        includePrivate: Boolean = false,
    ) = download(
        cfg = cfg,
        path = libraryPath(key, "source"),
        to = to,
        onProgress = onProgress,
        includePrivate = includePrivate && key.startsWith(LibraryItem.CUBICULUM_KEY_PREFIX),
    )

    /** Fetches installed and RAM-eligible Cubiculum models grouped by creation slot. */
    suspend fun cubiculumModels(cfg: ServerConfig): CubiculumModelsResponse = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/cubiculum/models").get().build() },
            read = { resp -> parseCubiculumModels(JSONObject(requireOkBody(resp))) },
        )
    }

    /** Lists Cubiculum works on the PC; includes private works only when [includePrivate] is true. */
    suspend fun cubiculumWorks(
        cfg: ServerConfig,
        includePrivate: Boolean = isPrivateUnlocked(),
    ): CubiculumGalleryResponse = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/cubiculum/works", includePrivate = includePrivate).get().build() },
            read = { resp ->
                val o = JSONObject(requireOkBody(resp))
                val arr = o.optJSONArray("items") ?: JSONArray()
                CubiculumGalleryResponse(
                    items = (0 until arr.length()).map { parseLibraryItem(arr.getJSONObject(it)) },
                    privateLockedCount = o.optInt("private_locked_count", 0),
                )
            },
        )
    }

    /** Toggles favourite status on a Cubiculum work and returns the new favourite state. */
    suspend fun toggleCubiculumFavourite(
        cfg: ServerConfig,
        workId: String,
        includePrivate: Boolean = isPrivateUnlocked(),
    ): Boolean = withContext(Dispatchers.IO) {
        val cleanId = workId.removePrefix(LibraryItem.CUBICULUM_KEY_PREFIX)
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c ->
                authedRequest(c, "/api/v1/cubiculum/works/$cleanId/favourite", includePrivate = includePrivate)
                    .post("{}".toRequestBody(jsonType))
                    .build()
            },
            read = { resp -> JSONObject(requireOkBody(resp)).optBoolean("favourite", false) },
        )
    }

    /** Whether it is a page with pictures to choose from. The PC looks only at the address. */
    suspend fun isGallery(cfg: ServerConfig, url: String): Boolean = withContext(Dispatchers.IO) {
        val payload = JSONObject().put("url", url).toString()
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.slow1m },
            buildReq = { c -> authedRequest(c, "/api/v1/gallery").post(payload.toRequestBody(jsonType)).build() },
            read = { JSONObject(requireOkBody(it)).optBoolean("gallery") },
        )
    }

    suspend fun playlist(cfg: ServerConfig, url: String): Playlist = withContext(Dispatchers.IO) {
        val payload = JSONObject().put("url", url).toString()
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.slow2m },
            buildReq = { c -> authedRequest(c, "/api/v1/playlist").post(payload.toRequestBody(jsonType)).build() },
            read = { resp -> parsePlaylist(JSONObject(requireOkBody(resp))) },
        )
    }

    suspend fun follows(cfg: ServerConfig): List<Follow> = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/follows").get().build() },
            read = { resp ->
                val arr = JSONObject(requireOkBody(resp)).optJSONArray("follows") ?: JSONArray()
                (0 until arr.length()).map { parseFollow(arr.getJSONObject(it)) }
            },
        )
    }

    /** Follows it, or changes what is done with its new videos. */
    suspend fun follow(cfg: ServerConfig, url: String, mode: IngestMode, wish: Wish = Wish()): Follow = withContext(Dispatchers.IO) {
        val payload = JSONObject().put("url", url).put("mode", mode.wire).put(wish).toString()
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.slow2m },
            buildReq = { c -> authedRequest(c, "/api/v1/follows").post(payload.toRequestBody(jsonType)).build() },
            read = { resp -> parseFollow(JSONObject(requireOkBody(resp))) },
        )
    }

    suspend fun unfollow(cfg: ServerConfig, id: String) = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/follows/$id").delete().build() },
            read = { requireOkBody(it) },
        )
        Unit
    }

    /** Looks for new videos now. Returns how many were added. */
    suspend fun checkFollows(cfg: ServerConfig): Int = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.slow10m },
            buildReq = { c -> authedRequest(c, "/api/v1/follows/check").post("{}".toRequestBody(jsonType)).build() },
            read = { JSONObject(requireOkBody(it)).optInt("added") },
        )
    }

    /** Asks for a small copy; it is there already if the answer says so. */
    suspend fun makeCopy(cfg: ServerConfig, key: String, preset: CopyPreset): LibraryItem = withContext(Dispatchers.IO) {
        val payload = JSONObject().put("preset", preset.wire).toString()
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/library/$key/copy").post(payload.toRequestBody(jsonType)).build() },
            read = { resp -> parseLibraryItem(JSONObject(requireOkBody(resp))) },
        )
    }

    /** Takes it off the list. The file stays on the PC. */
    suspend fun removeFromLibrary(cfg: ServerConfig, key: String) = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/library/$key").delete().build() },
            read = { requireOkBody(it) },
        )
        Unit
    }

    /** The small picture of a finished item, for the widget. */
    suspend fun libraryThumbnail(cfg: ServerConfig, key: String): ByteArray = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, libraryPath(key, "thumbnail")).get().build() },
            read = { resp ->
                if (!resp.isSuccessful) requireOkBody(resp)
                resp.body?.bytes() ?: throw IOException("Empty picture")
            },
        )
    }

    /** What the PC sent to this phone and has not arrived yet. Asking makes the phone known there as [phoneName]. */
    suspend fun outbox(cfg: ServerConfig, phoneName: String): List<Parcel> = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c -> authedRequest(c, "/api/v1/outbox").header(PHONE_NAME_HEADER, sanitizeHeaderValue(phoneName)).get().build() },
            read = { resp ->
                val arr = JSONObject(requireOkBody(resp)).optJSONArray("parcels") ?: JSONArray()
                (0 until arr.length()).mapNotNull { Parcel.parse(arr.getJSONObject(it)) }
            },
        )
    }

    suspend fun downloadParcel(
        cfg: ServerConfig,
        key: String,
        to: Arriving,
        onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
    ) = download(cfg, "/api/v1/outbox/$key/file", to, onProgress)

    /** Tells the PC that it need not keep this one any longer. */
    suspend fun parcelArrived(cfg: ServerConfig, key: String) = postSimple(cfg, "/api/v1/outbox/$key/arrived")

    suspend fun downloadFromLibrary(
        cfg: ServerConfig,
        key: String,
        to: Arriving,
        onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
        includePrivate: Boolean = isPrivateUnlocked(),
    ) = download(
        cfg = cfg,
        path = libraryPath(key, "file"),
        to = to,
        onProgress = onProgress,
        includePrivate = includePrivate &&
            (key.startsWith(LibraryItem.CUBICULUM_KEY_PREFIX) || key.startsWith(LibraryItem.FILM_DRAFT_KEY_PREFIX)),
    )

    /** Gets a file, or only what is missing of it if it is still the same one on the PC. */
    private suspend fun download(
        cfg: ServerConfig,
        path: String,
        to: Arriving,
        onProgress: (done: Long, total: Long) -> Unit,
        includePrivate: Boolean = false,
    ): Unit = withContext(Dispatchers.IO) {
        var activeCfg = cfg
        val here = to.arrived()?.takeIf { it.bytes > 0 }
        if (here != null) {
            val done = executeWithUpgrade(
                cfg = activeCfg,
                selectClient = { it.slow1m },
                buildReq = { c ->
                    authedRequest(c, path, includePrivate = includePrivate)
                        .header("Range", "bytes=${here.bytes}-")
                        .header("If-Range", here.version)
                        .get()
                        .build()
                },
                onUpgraded = { activeCfg = it },
                read = { resp ->
                    val same = resp.header("ETag") == here.version
                    val range = resp.header("Content-Range").orEmpty()
                    when {
                        resp.code == 206 && same && range.startsWith("bytes ${here.bytes}-") -> receive(resp, to, here.bytes, onProgress)
                        // Nothing is missing: only the end of the last try was.
                        resp.code == 416 && same && range == "bytes */${here.bytes}" -> onProgress(here.bytes, here.bytes)
                        resp.code == 200 -> receive(resp, to, 0, onProgress)
                        // A PC that can't say whether it is the same file.
                        resp.code == 206 || resp.code == 416 -> return@executeWithUpgrade false
                        else -> requireOkBody(resp)
                    }
                    true
                },
            )
            if (done) return@withContext
        }
        executeWithUpgrade(
            cfg = activeCfg,
            selectClient = { it.slow1m },
            buildReq = { c -> authedRequest(c, path, includePrivate = includePrivate).get().build() },
            read = { resp ->
                if (!resp.isSuccessful) requireOkBody(resp)
                receive(resp, to, 0, onProgress)
            },
        )
    }

    private suspend fun receive(resp: Response, to: Arriving, from: Long, onProgress: (done: Long, total: Long) -> Unit) {
        val body = resp.body ?: throw IOException("Empty download body")
        val total = body.contentLength().let { if (it < 0) -1 else from + it }
        var at = from
        val opened = try {
            to.open(from, resp.header("ETag"))
        } catch (e: IOException) {
            throw noRoom(e)
        }
        opened.use { output ->
            body.byteStream().use { input ->
                val buf = ByteArray(64 * 1024)
                while (true) {
                    currentCoroutineContext().ensureActive()
                    val n = input.read(buf)
                    if (n < 0) break
                    try {
                        output.write(buf, 0, n)
                    } catch (e: IOException) {
                        throw noRoom(e)
                    }
                    at += n
                    onProgress(at, total)
                }
            }
        }
        if (total >= 0 && at != total) throw IOException("The connection was lost")
    }

    /** Not a lost connection, so not an [IOException]: trying again wouldn't help. */
    private fun noRoom(e: IOException) = IllegalStateException("This phone can't store the file. Is there enough free space?", e)

    fun subscribeEvents(
        cfg: ServerConfig,
        onSnapshot: (List<PcQueueItem>) -> Unit,
        onUpdated: (PcQueueItem) -> Unit,
        onRemoved: (Long) -> Unit,
        onOutbox: (phoneTag: String) -> Unit = {},
        onStateChanged: (connected: Boolean) -> Unit,
    ): EventSource? {
        val host = resolvedHost(cfg)
        if (!cfg.isPaired || !LanGuard.isPrivateLanHost(host)) return null
        val req = authedRequest(cfg, "/api/v1/events", hostOverride = host)
            .header("Accept", "text/event-stream")
            .get()
            .build()
        val factory = EventSources.createFactory(bundleFor(cfg).sse)
        return factory.newEventSource(req, object : EventSourceListener() {
            override fun onOpen(eventSource: EventSource, response: Response) {
                onStateChanged(true)
            }

            override fun onEvent(eventSource: EventSource, id: String?, type: String?, data: String) {
                runCatching {
                    val obj = JSONObject(data)
                    when (obj.optString("type")) {
                        "snapshot" -> onSnapshot(parseItems(obj.optJSONArray("items") ?: JSONArray()))
                        "updated" -> onUpdated(parseItem(obj.getJSONObject("item")))
                        "removed" -> onRemoved(obj.getLong("id"))
                        "outbox" -> onOutbox(obj.getString("phone"))
                    }
                }
            }

            override fun onClosed(eventSource: EventSource) {
                onStateChanged(false)
            }

            override fun onFailure(eventSource: EventSource, t: Throwable?, response: Response?) {
                onStateChanged(false)
            }
        })
    }

    private suspend fun postSimple(cfg: ServerConfig, path: String) = withContext(Dispatchers.IO) {
        executeWithUpgrade(
            cfg = cfg,
            selectClient = { it.base },
            buildReq = { c ->
                authedRequest(c, path)
                    .post("{}".toRequestBody(jsonType))
                    .build()
            },
            read = { requireOkBody(it) },
        )
        Unit
    }

    private fun requireOkBody(resp: Response): String {
        val text = resp.body?.string().orEmpty()
        if (!resp.isSuccessful) throw refusal(resp.code, text)
        return text
    }

    private fun refusal(code: Int, body: String): PcException {
        val err = runCatching { JSONObject(body).optString("error") }.getOrNull()
        return PcException(code, err?.takeIf { it.isNotBlank() } ?: "Server returned HTTP $code")
    }

    companion object {
        internal const val PHONE_HEADER = "X-Phone-Id"
        private const val PHONE_NAME_HEADER = "X-Phone-Name"
        internal const val PRIVATE_HEADER = "X-Cubiculum-Private"
        private const val KEY_HEADER = "X-Item-Key"

        private val TLS_CONNECTION_SPEC: ConnectionSpec = ConnectionSpec.Builder(ConnectionSpec.RESTRICTED_TLS)
            .tlsVersions(TlsVersion.TLS_1_3, TlsVersion.TLS_1_2)
            .build()

        internal fun createTlsContext(tm: X509ExtendedTrustManager): SSLContext {
            val ctx = runCatching { SSLContext.getInstance("TLSv1.3") }
                .getOrElse { SSLContext.getInstance("TLS") }
            ctx.init(null, arrayOf(tm), SecureRandom())
            return ctx
        }

        internal fun buildPinnedClient(base: OkHttpClient, expectedSpkiSha256: ByteArray): OkHttpClient {
            val tm = PinnedSpkiTrustManager(expectedSpkiSha256)
            val ssl = createTlsContext(tm)
            return base.newBuilder()
                .sslSocketFactory(ssl.socketFactory, tm)
                .connectionSpecs(listOf(TLS_CONNECTION_SPEC))
                .hostnameVerifier { host, session ->
                    LanGuard.isPrivateLanHost(host) &&
                        runCatching { SpkiPin.matchesChain(session.peerCertificates, expectedSpkiSha256) }
                            .getOrDefault(false)
                }
                .build()
        }

        /** Whether trying again may help: the connection was lost, or the PC had trouble of its own. */
        fun isLost(e: Throwable): Boolean =
            if (e is PcException) e.code >= 500 || e.code == 408 || e.code == 429 else e is IOException

        private val MULTI_SPACE = Regex(" {2,}")
        private val SPACE_BEFORE_EXT = Regex("\\s+\\.([A-Za-z0-9]{1,10})$")

        /**
         * Folds common Unicode punctuation/diacritics and strips non-printable / non-ASCII
         * characters (`< 0x20 || > 0x7E`) so OkHttp `Request.Builder.header(...)` never throws
         * `IllegalArgumentException` on Unicode filenames or em-dash preset names.
         */
        fun sanitizeHeaderValue(raw: String): String {
            if (raw.isEmpty()) return ""
            val folded = buildString(raw.length) {
                for (ch in raw) {
                    when (ch) {
                        '\u2012', '\u2013', '\u2014', '\u2015', '\u2212' -> append('-')
                        '\u2018', '\u2019' -> append('\'')
                        '\u201C', '\u201D' -> append('"')
                        '\u2026' -> append("...")
                        '\u00D7' -> append('x')
                        '\u00A0', '\r', '\n', '\t' -> append(' ')
                        else -> append(ch)
                    }
                }
            }
            val normalized = Normalizer.normalize(folded, Normalizer.Form.NFKD)
            val ascii = buildString(normalized.length) {
                for (ch in normalized) {
                    val code = ch.code
                    if (code in 0x20..0x7E) append(ch)
                }
            }
            return ascii
                .replace(MULTI_SPACE, " ")
                .trim()
                .replace(SPACE_BEFORE_EXT, ".$1")
        }

        private fun sanitizeFilenameHeader(raw: String, fallback: String): String {
            val clean = sanitizeHeaderValue(raw)
            return when {
                clean.isBlank() -> fallback
                clean.startsWith('.') -> "upload$clean"
                else -> clean
            }
        }

        private fun JSONObject.put(wish: Wish) = apply {
            wish.style?.let { put("style", it.wire) }
            wish.size?.let { put("size", it.wire) }
        }

        private fun JSONObject.text(name: String) = if (isNull(name)) null else optString(name).takeIf { it.isNotBlank() }

        internal fun parsePlaylist(o: JSONObject): Playlist {
            val arr = o.optJSONArray("entries") ?: JSONArray()
            return Playlist(
                title = o.optString("title", ""),
                entries = (0 until arr.length()).map { arr.getJSONObject(it) }.map {
                    PlaylistEntry(
                        url = it.getString("url"),
                        title = it.text("title") ?: it.getString("url"),
                        seconds = if (it.isNull("seconds")) null else it.optDouble("seconds"),
                        live = it.optBoolean("live", false),
                    )
                },
            )
        }

        internal fun parseFollow(o: JSONObject): Follow = Follow(
            id = o.getString("id"),
            url = o.optString("url", ""),
            title = o.text("title") ?: o.optString("url", ""),
            mode = IngestMode.fromWire(o.optString("mode")),
            wish = Wish.fromWire(o.text("style"), o.text("size")),
            error = o.text("error"),
        )

        internal fun parseCubiculumModels(o: JSONObject): CubiculumModelsResponse {
            val slotsObj = o.optJSONObject("slots") ?: return CubiculumModelsResponse()
            val result = LinkedHashMap<String, List<CubiculumModelChoice>>()
            val keys = slotsObj.keys()
            while (keys.hasNext()) {
                val slotName = keys.next()
                val arr = slotsObj.optJSONArray(slotName) ?: continue
                val choices = (0 until arr.length()).mapNotNull { idx ->
                    val m = arr.optJSONObject(idx) ?: return@mapNotNull null
                    val id = m.optString("id", "").trim()
                    if (id.isEmpty()) return@mapNotNull null
                    CubiculumModelChoice(
                        id = id,
                        label = m.optString("label", id).ifBlank { id },
                        installed = m.optBoolean("installed", false),
                        ramOk = m.optBoolean("ram_ok", true),
                        isDefault = m.optBoolean("default", false),
                        blurb = m.optString("blurb", ""),
                    )
                }
                result[slotName] = choices
            }
            return CubiculumModelsResponse(slots = result)
        }

        internal fun parseLibraryItem(o: JSONObject): LibraryItem = LibraryItem(
            key = o.getString("key"),
            name = o.optString("name", ""),
            state = o.optString("state", "ready"),
            kind = o.text("kind"),
            width = if (o.isNull("width")) null else o.optInt("width"),
            height = if (o.isNull("height")) null else o.optInt("height"),
            seconds = if (o.isNull("seconds")) null else o.optDouble("seconds"),
            bytes = if (o.isNull("bytes")) null else o.optLong("bytes"),
            finishedAtMs = if (o.isNull("finished_unix_ms")) null else o.optLong("finished_unix_ms"),
            fraction = if (o.isNull("fraction")) null else o.optDouble("fraction").toFloat(),
            error = o.text("error"),
            copyOf = o.text("copy_of"),
            preset = o.text("preset"),
            prompt = o.text("prompt").orEmpty(),
            task = o.text("task").orEmpty(),
            favourite = o.optBoolean("favourite", false),
            adult = o.optBoolean("adult", false),
            model = o.text("model").orEmpty(),
            hasSource = o.optBoolean("has_source", false),
        )

        internal fun mergeMakeMetadata(
            requestJson: String,
            sourceWorkId: String? = null,
            filmSpotJson: String? = null,
        ): String {
            val cleanWorkId = sourceWorkId?.trim()?.takeIf { it.isNotEmpty() }
            val spot = FilmSpot.fromJson(filmSpotJson)
            if (cleanWorkId == null && spot == null) return requestJson
            return runCatching {
                val o = JSONObject(requestJson)
                if (cleanWorkId != null && !o.has("source_work_id")) {
                    o.put("source_work_id", cleanWorkId)
                }
                if (spot != null && !o.has("film_spot")) {
                    o.put("film_spot", spot.toJsonObject())
                }
                o.toString()
            }.getOrDefault(requestJson)
        }

        internal fun parsePresets(o: JSONObject): List<PresetSummary> {
            val arr = o.optJSONArray("presets") ?: JSONArray()
            return (0 until arr.length()).mapNotNull { i ->
                val p = arr.optJSONObject(i) ?: return@mapNotNull null
                val id = p.optString("id", "").ifBlank { p.optString("name", "") }.trim()
                if (id.isEmpty()) return@mapNotNull null
                val media = p.text("media") ?: when {
                    p.optBoolean("video", false) && p.optBoolean("picture", false) -> "both"
                    p.optBoolean("video", false) -> "video"
                    p.optBoolean("picture", false) -> "picture"
                    else -> "both"
                }
                PresetSummary(
                    id = id,
                    name = p.optString("name", id).ifBlank { id },
                    media = media,
                    blurb = p.optString("blurb", ""),
                    hdrCompatible = p.optBoolean("hdr_compatible", false),
                )
            }
        }

        internal fun parseFilmList(o: JSONObject): FilmListResponse {
            val arr = o.optJSONArray("films") ?: o.optJSONArray("items") ?: JSONArray()
            val films = (0 until arr.length()).mapNotNull { i -> arr.optJSONObject(i)?.let(::parseFilmSummary) }
            return FilmListResponse(
                films = films,
                privateLockedCount = o.optInt("private_locked_count", 0).coerceAtLeast(0),
            )
        }

        internal fun parseFilmSummary(o: JSONObject): FilmSummary = FilmSummary(
            id = o.optString("id", ""),
            name = o.optString("name", "").ifBlank { o.optString("id", "Film") },
            shotCount = o.optInt("shot_count", o.optInt("shots", 0)),
            outdatedCount = o.optInt("outdated_count", o.optInt("out_of_date", 0)),
            hasDraft = o.optBoolean("has_draft", false),
            isPrivate = o.optBoolean("is_private", o.optBoolean("private", false)),
            madeUnix = o.optLong("made_unix", 0L),
            shape = o.text("shape").orEmpty(),
            style = o.text("style").orEmpty(),
        )

        internal fun parseFilmShot(o: JSONObject, fallbackIndex: Int): FilmShot = FilmShot(
            id = o.optString("shot_id", "").ifBlank { o.optString("id", "") },
            index = o.optInt("index", fallbackIndex),
            start = o.optString("start", "picture"),
            picturePrompt = o.optString("picture", o.optString("picture_prompt", "")),
            motionPrompt = o.optString("motion", o.optString("motion_prompt", "")),
            stillWorkId = o.text("still_work_id") ?: o.text("still"),
            clipWorkId = o.text("clip_work_id") ?: o.text("clip"),
            approved = o.optBoolean("still_approved", o.optBoolean("approved", false)),
            stillFit = normalizeFit(o.optString("still_fit", "Missing")),
            clipFit = normalizeFit(o.optString("clip_fit", "Missing")),
            isPrivate = o.optBoolean("is_private", o.optBoolean("private", false)),
        )

        internal fun parseFilmDetail(o: JSONObject): FilmDetail {
            val arr = o.optJSONArray("shots") ?: JSONArray()
            val shots = (0 until arr.length()).mapNotNull { i ->
                arr.optJSONObject(i)?.let { parseFilmShot(it, i) }
            }
            val computedOutdated = shots.count {
                it.stillFit.equals("Changed", ignoreCase = true) ||
                    it.stillFit.equals("OutOfDate", ignoreCase = true) ||
                    it.clipFit.equals("Changed", ignoreCase = true) ||
                    it.clipFit.equals("OutOfDate", ignoreCase = true)
            }
            return FilmDetail(
                id = o.optString("id", ""),
                name = o.optString("name", "").ifBlank { o.optString("id", "Film") },
                style = o.text("style").orEmpty(),
                shape = o.text("shape").orEmpty(),
                isPrivate = o.optBoolean("is_private", o.optBoolean("private", false)),
                hasDraft = o.optBoolean("has_draft", false),
                outdatedCount = if (o.has("outdated_count")) o.optInt("outdated_count", computedOutdated) else computedOutdated,
                shots = shots,
            )
        }

        private fun normalizeFit(raw: String): String = when (raw.trim().lowercase()) {
            "good" -> "Good"
            "changed" -> "Changed"
            "out_of_date", "outofdate", "outdated" -> "OutOfDate"
            else -> "Missing"
        }

        fun defaultHttpClient(): OkHttpClient = OkHttpClient.Builder()
            .connectTimeout(5, TimeUnit.SECONDS)
            .readTimeout(15, TimeUnit.SECONDS)
            .writeTimeout(30, TimeUnit.SECONDS)
            .build()

        internal fun parseHealth(o: JSONObject): PcHealth = PcHealth(
            app = o.optString("app", "Officina"),
            hostName = o.optString("host_name", "Officina PC"),
            gpu = o.optString("gpu", "Unknown GPU"),
            hasNvenc = o.optBoolean("has_nvenc", false),
            aiEngine = o.optString("ai_engine").takeIf { it.isNotBlank() && it != "null" },
            ytdlpReady = o.optBoolean("ytdlp_ready", false),
            denoReady = o.optBoolean("deno_ready", false),
            comfyReady = o.optBoolean("comfy_ready", false),
            freeDownloadBytes = if (o.isNull("free_download_bytes")) null else o.optLong("free_download_bytes"),
            activeDownloads = o.optInt("active_downloads", 0),
            activeUpscale = o.optBoolean("active_upscale", false),
            queuedCount = o.optInt("queued_count", 0),
            defaultMode = IngestMode.fromWire(o.optString("default_mode")),
            features = o.optJSONArray("features")?.let { a -> (0 until a.length()).map { a.getString(it) }.toSet() }.orEmpty(),
            wake = o.optJSONObject("wake")?.let { w ->
                WakeTarget(
                    mac = w.text("mac"),
                    broadcast = w.text("broadcast"),
                    status = w.text("status"),
                    hint = w.text("hint"),
                )
            },
            spki = o.text("spki"),
            vapidPublicKey = o.text("vapid_public_key"),
            endpoints = o.optJSONObject("endpoints")?.let { e ->
                PcEndpoints(lan = e.text("lan"), tailscale = e.text("tailscale"))
            },
        )

        internal fun parseLinkInfo(o: JSONObject): LinkInfo = LinkInfo(
            site = o.optString("site", ""),
            title = o.optString("title", ""),
            seconds = if (o.isNull("seconds")) null else o.optDouble("seconds"),
            width = if (o.isNull("width")) null else o.optInt("width"),
            height = if (o.isNull("height")) null else o.optInt("height"),
            fps = if (o.isNull("fps")) null else o.optDouble("fps"),
            videoCodec = o.optString("video_codec").takeIf { it.isNotBlank() && it != "null" },
            audioCodec = o.optString("audio_codec").takeIf { it.isNotBlank() && it != "null" },
            sizeBytes = if (o.isNull("size")) null else o.optLong("size"),
        )

        internal fun parseItems(arr: JSONArray): List<PcQueueItem> =
            (0 until arr.length()).map { parseItem(arr.getJSONObject(it)) }

        internal fun parseItem(o: JSONObject): PcQueueItem = PcQueueItem(
            id = o.optLong("id"),
            name = o.optString("name", ""),
            kind = o.optString("kind").takeIf { it.isNotBlank() && it != "null" },
            link = o.optString("link").takeIf { it.isNotBlank() && it != "null" },
            mode = IngestMode.fromWire(o.optString("mode")),
            state = o.optString("state", "ready"),
            stage = o.optString("stage", ""),
            fraction = if (o.isNull("fraction")) null else o.optDouble("fraction").toFloat(),
            fps = if (o.isNull("fps")) null else o.optDouble("fps").toFloat(),
            speed = if (o.isNull("speed")) null else o.optDouble("speed").toFloat(),
            etaSecs = if (o.isNull("eta_secs")) null else o.optLong("eta_secs"),
            width = if (o.isNull("width")) null else o.optInt("width"),
            height = if (o.isNull("height")) null else o.optInt("height"),
            outWidth = if (o.isNull("out_width")) null else o.optInt("out_width"),
            outHeight = if (o.isNull("out_height")) null else o.optInt("out_height"),
            fileBytes = if (o.isNull("file_bytes")) null else o.optLong("file_bytes"),
            outBytes = if (o.isNull("out_bytes")) null else o.optLong("out_bytes"),
            summary = o.optString("summary", ""),
            error = o.optString("error").takeIf { it.isNotBlank() && it != "null" },
            hasThumbnail = o.optBoolean("has_thumbnail", false),
            hasOutput = o.optBoolean("has_output", false),
            outputName = o.optString("output_name").takeIf { it.isNotBlank() && it != "null" },
            key = o.text("key"),
            phone = o.text("phone"),
        )
    }
}
