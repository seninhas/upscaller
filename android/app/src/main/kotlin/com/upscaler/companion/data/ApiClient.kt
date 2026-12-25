package com.upscaler.companion.data

import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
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
import java.util.concurrent.TimeUnit

class ApiClient(
    private val client: OkHttpClient = defaultHttpClient(),
    private val phoneId: String = "",
    /** Files are sent in pieces of this size. The PC has each one on disk when it says so. */
    private val pieceBytes: Long = 64L * 1024 * 1024,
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
            .apply { if (phoneId.isNotEmpty()) header(PHONE_HEADER, phoneId) }
    }

    /** For players and picture loaders, which make their own requests. */
    fun headers(cfg: ServerConfig): Map<String, String> {
        requireLan(cfg)
        return mapOf("Authorization" to "Bearer ${cfg.token}", PHONE_HEADER to phoneId)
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

    fun libraryUrl(cfg: ServerConfig, key: String, part: String) = "${cfg.baseUrl}/api/v1/library/$key/$part"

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

    suspend fun ingestLink(cfg: ServerConfig, url: String, mode: IngestMode, key: String = "", wish: Wish = Wish()): PcQueueItem =
        withContext(Dispatchers.IO) {
            val payload = JSONObject()
                .put("url", url)
                .put("mode", mode.wire)
                .put(wish)
                .toString()
            val req = authedRequest(cfg, "/api/v1/ingest/link")
                .apply { if (key.isNotEmpty()) header(KEY_HEADER, key) }
                .post(payload.toRequestBody(jsonType))
                .build()
            client.newCall(req).execute().use { resp ->
                val body = requireOkBody(resp)
                parseItem(JSONObject(body))
            }
        }

    /** Part of [file], streamed without loading it into memory. */
    private inner class FilePart(val file: File, val from: Long, val length: Long, val onProgress: (at: Long) -> Unit) : RequestBody() {
        override fun contentType() = binaryType
        override fun contentLength() = length
        override fun writeTo(sink: BufferedSink) {
            FileInputStream(file).use { input ->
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
     * Sends a staged file. With [resume], for a PC that has [AppPrefs.RESUME], it goes on where an
     * earlier try with the same [key] stopped.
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
    ): PcQueueItem = withContext(Dispatchers.IO) {
        val total = file.length()
        val uploadClient = client.newBuilder()
            .writeTimeout(10, TimeUnit.MINUTES)
            .readTimeout(2, TimeUnit.MINUTES)
            .build()
        fun request(path: String, from: Long, length: Long) = authedRequest(cfg, path)
            .header("X-Filename", filename)
            .apply { if (key.isNotEmpty()) header(KEY_HEADER, key) }
            .header("X-Mode", mode.wire)
            .apply {
                wish.style?.let { header("X-Style", it.wire) }
                wish.size?.let { header("X-Size", it.wire) }
            }
            // Hear about a refusal (too large, wrong token) before sending the file, not after.
            .header("Expect", "100-continue")
            .post(FilePart(file, from, length) { onProgress(it, total) })

        var at = (if (resume && key.isNotEmpty()) arrivedOnPc(cfg, key) else null)
            ?: return@withContext uploadClient.answer(request("/api/v1/ingest/upload", 0, total).build()) { parseItem(JSONObject(requireOkBody(it))) }
        var corrected = 0
        var taken: PcQueueItem? = null
        while (taken == null) {
            // More than there is can't be this file.
            if (at > total) at = 0
            val req = request("/api/v1/ingest/piece", at, minOf(pieceBytes, total - at))
                .header("X-Offset", "$at")
                .header("X-File-Size", "$total")
                .build()
            uploadClient.answer(req) { resp ->
                if (resp.code == 202) {
                    taken = parseItem(JSONObject(requireOkBody(resp)))
                    return@answer
                }
                val text = resp.body?.string().orEmpty()
                val next = runCatching { JSONObject(text).getLong("offset") }.getOrNull()
                // The PC knows best where to go on, but it has to get somewhere.
                if (next == null || !(resp.code == 200 && next > at) && !(resp.code == 409 && corrected++ < 3)) throw refusal(resp.code, text)
                at = next
            }
        }
        taken!!
    }

    /** Asks for a picture. The [photo] it is made from is sent first, going on where an earlier try stopped. */
    suspend fun make(
        cfg: ServerConfig,
        key: String,
        request: String,
        photo: File? = null,
        filename: String = "",
        onProgress: (sentBytes: Long, totalBytes: Long) -> Unit = { _, _ -> },
    ): PcQueueItem = withContext(Dispatchers.IO) {
        if (photo != null) sendPhoto(cfg, key, photo, filename, onProgress)
        val req = authedRequest(cfg, "/api/v1/make").header(KEY_HEADER, key).post(request.toRequestBody(jsonType)).build()
        client.answer(req) { parseItem(JSONObject(requireOkBody(it))) }
    }

    private suspend fun sendPhoto(cfg: ServerConfig, key: String, photo: File, filename: String, onProgress: (Long, Long) -> Unit) {
        val total = photo.length()
        val uploadClient = client.newBuilder().writeTimeout(10, TimeUnit.MINUTES).readTimeout(2, TimeUnit.MINUTES).build()
        var at = arrivedOnPc(cfg, key) ?: 0
        var corrected = 0
        var there = false
        while (!there) {
            if (at > total) at = 0
            val req = authedRequest(cfg, "/api/v1/make/photo")
                .header("X-Filename", filename)
                .header(KEY_HEADER, key)
                .header("X-Offset", "$at")
                .header("X-File-Size", "$total")
                .header("Expect", "100-continue")
                .post(FilePart(photo, at, minOf(pieceBytes, total - at)) { onProgress(it, total) })
                .build()
            uploadClient.answer(req) { resp ->
                val text = resp.body?.string().orEmpty()
                val next = runCatching { JSONObject(text).getLong("offset") }.getOrNull()
                when {
                    resp.code == 202 -> there = true
                    next != null && (resp.code == 200 && next > at || resp.code == 409 && corrected++ < 3) -> at = next
                    else -> throw refusal(resp.code, text)
                }
            }
        }
    }

    /** How much of an item the PC has from an earlier try; null if it can't go on from there. */
    private suspend fun arrivedOnPc(cfg: ServerConfig, key: String): Long? {
        val req = authedRequest(cfg, "/api/v1/ingest/piece").header(KEY_HEADER, key).get().build()
        return client.answer(req) { resp -> if (resp.code == 404) null else JSONObject(requireOkBody(resp)).getLong("offset") }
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

    /** Stops the item this phone sent as [key]. One that isn't in the queue any more has ended by itself. */
    suspend fun cancelByKey(cfg: ServerConfig, key: String) {
        items(cfg).firstOrNull { it.key == key }?.let { cancelItem(cfg, it.id) }
    }

    /** The upload [key] was cancelled: the PC drops what it has of it, or stops it if it got all of it just before. */
    suspend fun dropUpload(cfg: ServerConfig, key: String) {
        val req = authedRequest(cfg, "/api/v1/ingest/piece").header(KEY_HEADER, key).delete().build()
        // An older PC doesn't know this, and drops it by itself after three days.
        client.answer(req) { it.code }
        cancelByKey(cfg, key)
    }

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
        to: Arriving,
        onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
    ) = download(cfg, "/api/v1/items/$id/output", to, onProgress)

    suspend fun library(cfg: ServerConfig): List<LibraryItem> = withContext(Dispatchers.IO) {
        client.newCall(authedRequest(cfg, "/api/v1/library").get().build()).execute().use { resp ->
            val arr = JSONObject(requireOkBody(resp)).optJSONArray("items") ?: JSONArray()
            (0 until arr.length()).map { parseLibraryItem(arr.getJSONObject(it)) }
        }
    }

    /** Whether it is a page with pictures to choose from. The PC looks only at the address. */
    suspend fun isGallery(cfg: ServerConfig, url: String): Boolean = withContext(Dispatchers.IO) {
        val body = JSONObject().put("url", url).toString().toRequestBody(jsonType)
        patient(1).newCall(authedRequest(cfg, "/api/v1/gallery").post(body).build()).execute().use {
            JSONObject(requireOkBody(it)).optBoolean("gallery")
        }
    }

    private fun patient(minutes: Long) = client.newBuilder().readTimeout(minutes, TimeUnit.MINUTES).build()

    suspend fun playlist(cfg: ServerConfig, url: String): Playlist = withContext(Dispatchers.IO) {
        val body = JSONObject().put("url", url).toString().toRequestBody(jsonType)
        patient(2).newCall(authedRequest(cfg, "/api/v1/playlist").post(body).build()).execute().use { resp ->
            parsePlaylist(JSONObject(requireOkBody(resp)))
        }
    }

    suspend fun follows(cfg: ServerConfig): List<Follow> = withContext(Dispatchers.IO) {
        client.newCall(authedRequest(cfg, "/api/v1/follows").get().build()).execute().use { resp ->
            val arr = JSONObject(requireOkBody(resp)).optJSONArray("follows") ?: JSONArray()
            (0 until arr.length()).map { parseFollow(arr.getJSONObject(it)) }
        }
    }

    /** Follows it, or changes what is done with its new videos. */
    suspend fun follow(cfg: ServerConfig, url: String, mode: IngestMode, wish: Wish = Wish()): Follow = withContext(Dispatchers.IO) {
        val body = JSONObject().put("url", url).put("mode", mode.wire).put(wish).toString().toRequestBody(jsonType)
        patient(2).newCall(authedRequest(cfg, "/api/v1/follows").post(body).build()).execute().use { resp ->
            parseFollow(JSONObject(requireOkBody(resp)))
        }
    }

    suspend fun unfollow(cfg: ServerConfig, id: String) = withContext(Dispatchers.IO) {
        client.newCall(authedRequest(cfg, "/api/v1/follows/$id").delete().build()).execute().use { requireOkBody(it) }
        Unit
    }

    /** Looks for new videos now. Returns how many were added. */
    suspend fun checkFollows(cfg: ServerConfig): Int = withContext(Dispatchers.IO) {
        val req = authedRequest(cfg, "/api/v1/follows/check").post("{}".toRequestBody(jsonType)).build()
        patient(10).newCall(req).execute().use { JSONObject(requireOkBody(it)).optInt("added") }
    }

    /** Asks for a small copy; it is there already if the answer says so. */
    suspend fun makeCopy(cfg: ServerConfig, key: String, preset: CopyPreset): LibraryItem = withContext(Dispatchers.IO) {
        val body = JSONObject().put("preset", preset.wire).toString().toRequestBody(jsonType)
        client.newCall(authedRequest(cfg, "/api/v1/library/$key/copy").post(body).build()).execute().use { resp ->
            parseLibraryItem(JSONObject(requireOkBody(resp)))
        }
    }

    /** Takes it off the list. The file stays on the PC. */
    suspend fun removeFromLibrary(cfg: ServerConfig, key: String) = withContext(Dispatchers.IO) {
        client.newCall(authedRequest(cfg, "/api/v1/library/$key").delete().build()).execute().use { requireOkBody(it) }
        Unit
    }

    suspend fun downloadFromLibrary(
        cfg: ServerConfig,
        key: String,
        to: Arriving,
        onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
    ) = download(cfg, "/api/v1/library/$key/file", to, onProgress)

    /** Gets a file, or only what is missing of it if it is still the same one on the PC. */
    private suspend fun download(
        cfg: ServerConfig,
        path: String,
        to: Arriving,
        onProgress: (done: Long, total: Long) -> Unit,
    ): Unit = withContext(Dispatchers.IO) {
        val slow = patient(1)
        val here = to.arrived()?.takeIf { it.bytes > 0 }
        if (here != null) {
            val req = authedRequest(cfg, path).header("Range", "bytes=${here.bytes}-").header("If-Range", here.version).get().build()
            val done = slow.answer(req) { resp ->
                val same = resp.header("ETag") == here.version
                val range = resp.header("Content-Range").orEmpty()
                when {
                    resp.code == 206 && same && range.startsWith("bytes ${here.bytes}-") -> receive(resp, to, here.bytes, onProgress)
                    // Nothing is missing: only the end of the last try was.
                    resp.code == 416 && same && range == "bytes */${here.bytes}" -> onProgress(here.bytes, here.bytes)
                    resp.code == 200 -> receive(resp, to, 0, onProgress)
                    // A PC that can't say whether it is the same file.
                    resp.code == 206 || resp.code == 416 -> return@answer false
                    else -> requireOkBody(resp)
                }
                true
            }
            if (done) return@withContext
        }
        slow.answer(authedRequest(cfg, path).get().build()) { resp ->
            if (!resp.isSuccessful) requireOkBody(resp)
            receive(resp, to, 0, onProgress)
        }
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
        if (!resp.isSuccessful) throw refusal(resp.code, text)
        return text
    }

    private fun refusal(code: Int, body: String): PcException {
        val err = runCatching { JSONObject(body).optString("error") }.getOrNull()
        return PcException(code, err?.takeIf { it.isNotBlank() } ?: "Server returned HTTP $code")
    }

    companion object {
        private const val PHONE_HEADER = "X-Phone-Id"
        private const val KEY_HEADER = "X-Item-Key"

        /** Whether trying again may help: the connection was lost, or the PC had trouble of its own. */
        fun isLost(e: Throwable): Boolean =
            if (e is PcException) e.code >= 500 || e.code == 408 || e.code == 429 else e is IOException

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
        )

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
            features = o.optJSONArray("features")?.let { a -> (0 until a.length()).map { a.getString(it) }.toSet() }.orEmpty(),
            wake = o.optJSONObject("wake")?.let { WakeTarget(it.optString("mac"), it.optString("broadcast")) },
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
