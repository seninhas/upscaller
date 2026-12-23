package com.upscaler.companion.data

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import okhttp3.sse.EventSource
import okhttp3.sse.EventSourceListener
import okhttp3.sse.EventSources
import okio.BufferedSink
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.io.IOException
import java.io.OutputStream
import java.util.concurrent.TimeUnit

class ApiClient(
    private val client: OkHttpClient = defaultHttpClient(),
) {
    private val jsonType = "application/json; charset=utf-8".toMediaType()
    private val binaryType = "application/octet-stream".toMediaType()

    private fun requireLan(cfg: ServerConfig) {
        if (!cfg.isPaired) throw IOException("Not paired with a Windows PC yet")
        if (!LanGuard.isPrivateLanHost(cfg.host)) {
            throw SecurityException("Refusing to send credentials to non-LAN host: ${cfg.host}")
        }
    }

    private fun authedRequest(cfg: ServerConfig, path: String): Request.Builder {
        requireLan(cfg)
        return Request.Builder()
            .url("${cfg.baseUrl}$path")
            .header("Authorization", "Bearer ${cfg.token}")
    }

    suspend fun ping(cfg: ServerConfig): Boolean = withContext(Dispatchers.IO) {
        if (!cfg.isPaired || !LanGuard.isPrivateLanHost(cfg.host)) return@withContext false
        val quick = client.newBuilder()
            .connectTimeout(2, TimeUnit.SECONDS)
            .readTimeout(2, TimeUnit.SECONDS)
            .build()
        runCatching {
            val req = Request.Builder().url("${cfg.baseUrl}/api/v1/ping").get().build()
            quick.newCall(req).execute().use { it.isSuccessful }
        }.getOrDefault(false)
    }

    /** Whether the server at [cfg]'s address knows [cfg]'s token. The token itself isn't sent. */
    suspend fun isPairedPc(cfg: ServerConfig): Boolean = withContext(Dispatchers.IO) {
        if (!cfg.isPaired || !LanGuard.isPrivateLanHost(cfg.host)) return@withContext false
        val quick = client.newBuilder()
            .connectTimeout(2, TimeUnit.SECONDS)
            .readTimeout(2, TimeUnit.SECONDS)
            .followRedirects(false)
            .build()
        val nonce = IdentityProof.nonce()
        runCatching {
            val req = Request.Builder().url("${cfg.baseUrl}/api/v1/verify?nonce=$nonce").get().build()
            quick.newCall(req).execute().use { resp ->
                resp.isSuccessful &&
                    JSONObject(resp.body?.string().orEmpty()).optString("proof") == IdentityProof.of(cfg.token, nonce)
            }
        }.getOrDefault(false)
    }

    suspend fun health(cfg: ServerConfig): PcHealth = withContext(Dispatchers.IO) {
        val req = authedRequest(cfg, "/api/v1/health").get().build()
        client.newCall(req).execute().use { resp ->
            val body = requireOkBody(resp)
            parseHealth(JSONObject(body))
        }
    }

    suspend fun linkInfo(cfg: ServerConfig, url: String): LinkInfo = withContext(Dispatchers.IO) {
        val payload = JSONObject().put("url", url).toString()
        val req = authedRequest(cfg, "/api/v1/info")
            .post(payload.toRequestBody(jsonType))
            .build()
        val slow = client.newBuilder().readTimeout(30, TimeUnit.SECONDS).build()
        slow.newCall(req).execute().use { resp ->
            val body = requireOkBody(resp)
            parseLinkInfo(JSONObject(body))
        }
    }

    suspend fun items(cfg: ServerConfig): List<PcQueueItem> = withContext(Dispatchers.IO) {
        val req = authedRequest(cfg, "/api/v1/items").get().build()
        client.newCall(req).execute().use { resp ->
            val body = requireOkBody(resp)
            val arr = JSONObject(body).optJSONArray("items") ?: JSONArray()
            parseItems(arr)
        }
    }

    suspend fun ingestLink(cfg: ServerConfig, url: String, mode: IngestMode): PcQueueItem =
        withContext(Dispatchers.IO) {
            val payload = JSONObject()
                .put("url", url)
                .put("mode", mode.wire)
                .toString()
            val req = authedRequest(cfg, "/api/v1/ingest/link")
                .post(payload.toRequestBody(jsonType))
                .build()
            client.newCall(req).execute().use { resp ->
                val body = requireOkBody(resp)
                parseItem(JSONObject(body))
            }
        }

    /**
     * Streams a staged file to the PC in 64 KB chunks without loading the file into RAM.
     */
    suspend fun ingestFile(
        cfg: ServerConfig,
        file: File,
        filename: String,
        mode: IngestMode,
        onProgress: (sentBytes: Long, totalBytes: Long) -> Unit = { _, _ -> },
    ): PcQueueItem = withContext(Dispatchers.IO) {
        val total = file.length()
        val body = object : RequestBody() {
            override fun contentType() = binaryType
            override fun contentLength() = total
            override fun writeTo(sink: BufferedSink) {
                FileInputStream(file).use { input ->
                    val buf = ByteArray(64 * 1024)
                    var sent = 0L
                    while (true) {
                        val n = input.read(buf)
                        if (n <= 0) break
                        sink.write(buf, 0, n)
                        sent += n
                        onProgress(sent, total)
                    }
                    sink.flush()
                }
            }
        }
        val uploadClient = client.newBuilder()
            .writeTimeout(10, TimeUnit.MINUTES)
            .readTimeout(2, TimeUnit.MINUTES)
            .build()
        val req = authedRequest(cfg, "/api/v1/ingest/upload")
            .header("X-Filename", filename)
            .header("X-Mode", mode.wire)
            // Hear about a refusal (too large, wrong token) before sending the file, not after.
            .header("Expect", "100-continue")
            .post(body)
            .build()
        uploadClient.newCall(req).execute().use { resp ->
            val text = requireOkBody(resp)
            parseItem(JSONObject(text))
        }
    }

    /** The PC answered with an error. */
    class PcException(val code: Int, message: String) : IOException(message) {
        /** It would say the same to the same item again. */
        val isFinal: Boolean get() = code == 400 || code == 413 || code == 415 || code == 422

        /** It doesn't know this phone's token (any more). */
        val isPairingRefused: Boolean get() = code == 401 || code == 403
    }

    /** The PC runs a version from before phone checks. */
    class PcTooOldException : IOException("Upscaler on the PC is too old")

    suspend fun sendReport(cfg: ServerConfig, json: String) = withContext(Dispatchers.IO) {
        val req = authedRequest(cfg, "/api/v1/diagnostics").post(json.toRequestBody(jsonType)).build()
        client.newCall(req).execute().use { resp ->
            if (resp.code == 404) throw PcTooOldException()
            requireOkBody(resp)
        }
        Unit
    }

    suspend fun startItem(cfg: ServerConfig, id: Long) = postSimple(cfg, "/api/v1/items/$id/start")
    suspend fun startAll(cfg: ServerConfig) = postSimple(cfg, "/api/v1/items/start-all")
    suspend fun cancelItem(cfg: ServerConfig, id: Long) = postSimple(cfg, "/api/v1/items/$id/cancel")
    suspend fun retryItem(cfg: ServerConfig, id: Long) = postSimple(cfg, "/api/v1/items/$id/retry")

    suspend fun removeItem(cfg: ServerConfig, id: Long) = withContext(Dispatchers.IO) {
        val req = authedRequest(cfg, "/api/v1/items/$id").delete().build()
        client.newCall(req).execute().use { requireOkBody(it) }
    }

    suspend fun updateYtdlp(cfg: ServerConfig): String = withContext(Dispatchers.IO) {
        val slow = client.newBuilder().readTimeout(90, TimeUnit.SECONDS).build()
        val req = authedRequest(cfg, "/api/v1/ytdlp/update")
            .post("{}".toRequestBody(jsonType))
            .build()
        slow.newCall(req).execute().use { resp ->
            val body = requireOkBody(resp)
            JSONObject(body).optString("message", "Updated")
        }
    }

    suspend fun downloadOutput(
        cfg: ServerConfig,
        id: Long,
        output: OutputStream,
        onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
    ): String = withContext(Dispatchers.IO) {
        val dlClient = client.newBuilder().readTimeout(10, TimeUnit.MINUTES).build()
        val req = authedRequest(cfg, "/api/v1/items/$id/output").get().build()
        dlClient.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) {
                throw IOException("Download failed (${resp.code})")
            }
            val contentType = resp.header("Content-Type") ?: "application/octet-stream"
            val body = resp.body ?: throw IOException("Empty download body")
            val total = body.contentLength()
            body.byteStream().use { input ->
                val buf = ByteArray(64 * 1024)
                var copied = 0L
                while (true) {
                    val n = input.read(buf)
                    if (n <= 0) break
                    output.write(buf, 0, n)
                    copied += n
                    onProgress(copied, total)
                }
                output.flush()
            }
            contentType
        }
    }

    fun subscribeEvents(
        cfg: ServerConfig,
        onSnapshot: (List<PcQueueItem>) -> Unit,
        onUpdated: (PcQueueItem) -> Unit,
        onRemoved: (Long) -> Unit,
        onStateChanged: (connected: Boolean) -> Unit,
    ): EventSource? {
        if (!cfg.isPaired || !LanGuard.isPrivateLanHost(cfg.host)) return null
        val sseClient = client.newBuilder()
            .readTimeout(0, TimeUnit.MILLISECONDS)
            .build()
        val req = authedRequest(cfg, "/api/v1/events")
            .header("Accept", "text/event-stream")
            .get()
            .build()
        val factory = EventSources.createFactory(sseClient)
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
        val req = authedRequest(cfg, path)
            .post("{}".toRequestBody(jsonType))
            .build()
        client.newCall(req).execute().use { requireOkBody(it) }
    }

    private fun requireOkBody(resp: Response): String {
        val text = resp.body?.string().orEmpty()
        if (!resp.isSuccessful) {
            val err = runCatching { JSONObject(text).optString("error") }.getOrNull()
            throw PcException(resp.code, err?.takeIf { it.isNotBlank() } ?: "Server returned HTTP ${resp.code}")
        }
        return text
    }

    companion object {
        fun defaultHttpClient(): OkHttpClient = OkHttpClient.Builder()
            .connectTimeout(5, TimeUnit.SECONDS)
            .readTimeout(15, TimeUnit.SECONDS)
            .writeTimeout(30, TimeUnit.SECONDS)
            .build()

        internal fun parseHealth(o: JSONObject): PcHealth = PcHealth(
            app = o.optString("app", "Upscaler"),
            hostName = o.optString("host_name", "Upscaler PC"),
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
        )
    }
}
