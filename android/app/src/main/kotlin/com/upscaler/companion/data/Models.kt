package com.upscaler.companion.data

import org.json.JSONObject
import java.net.URLDecoder
import java.nio.charset.StandardCharsets

enum class IngestMode(val wire: String, val label: String, val blurb: String) {
    QUEUE("queue", "Queue", "Download/copy to PC and wait for Start"),
    UPSCALE("upscale", "Auto-upscale", "Download/copy and upscale immediately on GPU"),
    DOWNLOAD_ONLY("download_only", "Download only", "Save original into Videos\\Downloaded");

    companion object {
        fun fromWire(value: String?): IngestMode =
            entries.firstOrNull { it.wire.equals(value?.trim(), ignoreCase = true) } ?: QUEUE
    }
}

/** How something is to be upscaled. Null leaves it to the PC, as does what a file can't have. */
data class Wish(val style: Style? = null, val size: WishedSize? = null) {
    val labels: List<String> get() = listOfNotNull(style?.label, size?.label)

    companion object {
        fun fromWire(style: String?, size: String?) =
            Wish(Style.entries.firstOrNull { it.wire == style }, WishedSize.entries.firstOrNull { it.wire == size })
    }
}

/** The PC's two AI styles. */
enum class Style(val wire: String, val label: String) {
    NATURAL("natural", "Natural"),
    SHARP("sharp", "Sharp"),
}

/** Sizes that videos and pictures both can have. */
enum class WishedSize(val wire: String, val label: String) {
    TWICE("2x", "2×"),
    FOUR_K("4k", "4K"),
}

data class ServerConfig(
    val host: String = "",
    val port: Int = 7865,
    val token: String = "",
    val pcName: String = "Officina PC",
    val defaultMode: IngestMode = IngestMode.QUEUE,
) {
    val isPaired: Boolean
        get() = host.isNotBlank() && port in 1..65535 && token.length >= 16

    val baseUrl: String
        get() = "http://${host.trim()}:$port"
}

data class PcHealth(
    val app: String,
    val hostName: String,
    val gpu: String,
    val hasNvenc: Boolean,
    val aiEngine: String?,
    val ytdlpReady: Boolean,
    val denoReady: Boolean,
    val comfyReady: Boolean,
    val freeDownloadBytes: Long?,
    val activeDownloads: Int,
    val activeUpscale: Boolean,
    val queuedCount: Int,
    val defaultMode: IngestMode,
    /** What this version of the PC program can do. */
    val features: Set<String> = emptySet(),
    val wake: WakeTarget? = null,
)

data class LinkInfo(
    val site: String,
    val title: String,
    val seconds: Double?,
    val width: Int?,
    val height: Int?,
    val fps: Double?,
    val videoCodec: String?,
    val audioCodec: String?,
    val sizeBytes: Long?,
)

data class PcQueueItem(
    val id: Long,
    val name: String,
    val kind: String?,
    val link: String?,
    val mode: IngestMode,
    val state: String,
    val stage: String,
    val fraction: Float?,
    val fps: Float?,
    val speed: Float?,
    val etaSecs: Long?,
    val width: Int?,
    val height: Int?,
    val outWidth: Int?,
    val outHeight: Int?,
    val fileBytes: Long?,
    val outBytes: Long?,
    val summary: String,
    val error: String?,
    val hasThumbnail: Boolean,
    val hasOutput: Boolean,
    val outputName: String?,
    /** For an item a phone sent: its lasting name, and that phone's public one. */
    val key: String? = null,
    val phone: String? = null,
)

/** A finished item this phone sent, a small copy of one, or a Cubiculum gallery work. */
data class LibraryItem(
    val key: String,
    val name: String,
    /** "ready", or for a copy also "making" or "failed". */
    val state: String,
    val kind: String?,
    val width: Int?,
    val height: Int?,
    val seconds: Double?,
    val bytes: Long?,
    val finishedAtMs: Long?,
    val fraction: Float?,
    val error: String?,
    val copyOf: String?,
    val preset: String?,
    val prompt: String = "",
    val task: String = "",
    val favourite: Boolean = false,
    val adult: Boolean = false,
    val model: String = "",
) {
    val isReady: Boolean get() = state == "ready"
    val isImage: Boolean get() = kind == "image"
    val isCubiculum: Boolean get() = key.startsWith(CUBICULUM_KEY_PREFIX)
    val cubiculumWorkId: String? get() = if (isCubiculum) key.removePrefix(CUBICULUM_KEY_PREFIX) else null

    companion object {
        const val CUBICULUM_KEY_PREFIX = "cub:"
    }
}

/** Works returned by the PC's Cubiculum gallery endpoint. */
data class CubiculumGalleryResponse(
    val items: List<LibraryItem>,
    val privateLockedCount: Int,
)

/** One model option returned by `GET /api/v1/cubiculum/models`. */
data class CubiculumModelChoice(
    val id: String,
    val label: String,
    val installed: Boolean,
    val ramOk: Boolean,
    val isDefault: Boolean,
    val blurb: String = "",
) {
    val selectable: Boolean get() = installed && ramOk
}

/** Contextual Cubiculum model options grouped by creation slot (`picture`, `edit`, `animate`, `clip`). */
data class CubiculumModelsResponse(
    val slots: Map<String, List<CubiculumModelChoice>> = emptyMap(),
) {
    fun selectableFor(kind: MakeKind): List<CubiculumModelChoice> =
        slots[kind.wire].orEmpty().filter { it.selectable }
}

/** The small copies the PC can make. */
enum class CopyPreset(val wire: String, val label: String) {
    PHONE("phone", "For phone and TV"),
    MB25("25mb", "Under 25 MB"),
    MB10("10mb", "Under 10 MB"),
}

/** The shapes a picture or clip from a description can have. */
enum class PictureShape(val wire: String, val label: String) {
    SQUARE("square", "Square"),
    PORTRAIT("portrait", "Portrait"),
    TALL("tall", "Tall"),
    LANDSCAPE("landscape", "Landscape"),
    WIDE("wide", "Wide"),
}

/** What Cubiculum is asked to create on the PC. */
enum class MakeKind(val wire: String, val label: String) {
    PICTURE("picture", "Picture"),
    EDIT("edit", "Edit"),
    ANIMATE("animate", "Animate"),
    CLIP("clip", "Clip");

    val needsPhoto: Boolean get() = this == EDIT || this == ANIMATE
    val isVideo: Boolean get() = this == ANIMATE || this == CLIP

    companion object {
        fun fromWire(value: String?): MakeKind =
            entries.firstOrNull { it.wire.equals(value?.trim(), ignoreCase = true) } ?: PICTURE
    }
}

/** Optional AI upscale finishing pass applied after creation. */
enum class FinishScale(val wire: String) {
    OFF("off"),
    HD("hd"),
    UHD4K("uhd4k");

    companion object {
        fun fromWire(value: String?): FinishScale =
            entries.firstOrNull { it.wire.equals(value?.trim(), ignoreCase = true) } ?: OFF
    }
}

/** A creation request for the PC: picture, photo edit, animated photo, or text-to-video clip. */
data class MakeRequest(
    val prompt: String,
    val shape: PictureShape = PictureShape.SQUARE,
    val best: Boolean = false,
    val photo: Boolean = false,
    val kind: MakeKind = if (photo) MakeKind.EDIT else MakeKind.PICTURE,
    val duration: Int = 3,
    val mask: Boolean = false,
    val finishScale: FinishScale = FinishScale.OFF,
    val finishSmooth: Boolean = false,
    val finishFaces: Boolean = false,
    val sourceUrl: String? = null,
    val refCount: Int = 0,
    val modelOverride: String? = null,
) {
    fun toJson(): String = JSONObject()
        .put("kind", kind.wire)
        .put("prompt", prompt)
        .put("shape", shape.wire)
        .put("quality", if (best) "best" else "fast")
        .put("duration", duration)
        .put("photo", photo)
        .put("mask", mask)
        .put("finish_scale", finishScale.wire)
        .put("finish_smooth", finishSmooth)
        .put("finish_faces", finishFaces)
        .apply {
            sourceUrl?.trim()?.takeIf { it.isNotEmpty() }?.let { put("source_url", it) }
            if (refCount > 0) put("ref_count", refCount)
            modelOverride?.trim()?.takeIf { it.isNotEmpty() }?.let { put("model_override", it) }
        }
        .toString()

    companion object {
        fun fromJson(raw: String): MakeRequest {
            val o = JSONObject(raw)
            val photo = o.optBoolean("photo", false)
            val kindWire = o.optString("kind", "").takeIf { it.isNotBlank() }
            val kind = if (kindWire != null) MakeKind.fromWire(kindWire) else if (photo) MakeKind.EDIT else MakeKind.PICTURE
            val shapeWire = o.optString("shape", PictureShape.SQUARE.wire)
            val shape = PictureShape.entries.firstOrNull { it.wire.equals(shapeWire, ignoreCase = true) } ?: PictureShape.SQUARE
            val duration = o.optInt("duration", 3).takeIf { it in VALID_DURATIONS } ?: 3
            return MakeRequest(
                prompt = o.optString("prompt", ""),
                shape = shape,
                best = o.optString("quality", "fast").equals("best", ignoreCase = true),
                photo = photo,
                kind = kind,
                duration = duration,
                mask = o.optBoolean("mask", false),
                finishScale = FinishScale.fromWire(o.optString("finish_scale", FinishScale.OFF.wire)),
                finishSmooth = o.optBoolean("finish_smooth", false),
                finishFaces = o.optBoolean("finish_faces", false),
                sourceUrl = if (o.isNull("source_url")) null else o.optString("source_url", "").trim().takeIf { it.isNotEmpty() },
                refCount = o.optInt("ref_count", 0).coerceAtLeast(0),
                modelOverride = if (o.isNull("model_override")) null else o.optString("model_override", "").trim().takeIf { it.isNotEmpty() },
            )
        }

        private val VALID_DURATIONS = setOf(2, 3, 5)
    }
}

/** The videos of a playlist or channel, or the pictures of a page. */
data class Playlist(val title: String, val entries: List<PlaylistEntry>)

data class PlaylistEntry(val url: String, val title: String, val seconds: Double?, val live: Boolean)

/** A channel or playlist the PC looks at for new videos. */
data class Follow(val id: String, val url: String, val title: String, val mode: IngestMode, val error: String?, val wish: Wish = Wish())

data class PairingUri(
    val name: String,
    val host: String,
    val port: Int,
    val token: String,
) {
    companion object {
        fun parse(raw: String): PairingUri? {
            val trimmed = raw.trim()
            val query = when {
                trimmed.startsWith("nuntius://pair?") -> trimmed.substringAfter("nuntius://pair?")
                trimmed.startsWith("upscaler://pair?") -> trimmed.substringAfter("upscaler://pair?")
                else -> return null
            }
            val params = mutableMapOf<String, String>()
            for (pair in query.split('&')) {
                val idx = pair.indexOf('=')
                if (idx <= 0) continue
                val key = pair.substring(0, idx)
                val value = URLDecoder.decode(pair.substring(idx + 1), StandardCharsets.UTF_8.name())
                params[key] = value
            }
            val host = params["host"]?.trim().orEmpty()
            val port = params["port"]?.toIntOrNull() ?: return null
            val token = params["token"]?.trim().orEmpty()
            val name = params["name"]?.trim().takeUnless { it.isNullOrEmpty() } ?: "Officina PC"
            if (host.isEmpty() || port !in 1..65535 || token.length < 16) return null
            if (!LanGuard.isPrivateLanHost(host)) return null
            return PairingUri(name = name, host = host, port = port, token = token)
        }
    }
}

/**
 * Enforces that the Bearer token is only ever sent over private Wi-Fi LAN / local hosts,
 * never to arbitrary public IP addresses.
 */
object LanGuard {
    fun isPrivateLanHost(host: String): Boolean {
        val h = host.trim().lowercase()
        if (h.isEmpty()) return false
        if (h == "localhost" || h == "127.0.0.1" || h.endsWith(".local")) return true
        val parts = h.split('.')
        if (parts.size != 4) return false
        val octets = parts.map { it.toIntOrNull() ?: return false }
        if (octets.any { it !in 0..255 }) return false
        val (a, b, _, _) = octets
        return when {
            a == 10 -> true                         // 10.0.0.0/8
            a == 192 && b == 168 -> true            // 192.168.0.0/16
            a == 172 && b in 16..31 -> true         // 172.16.0.0/12
            a == 169 && b == 254 -> true            // link-local
            a == 100 && b in 64..127 -> true        // CGNAT / Tailscale
            a == 127 -> true                        // loopback
            else -> false
        }
    }
}

/**
 * Extracts clean http(s) URLs from Android ACTION_SEND text (which often includes a page
 * title, hashtags, or surrounding prose from YouTube, X, Reddit, or browsers).
 */
object ShareTextParser {
    private val URL_REGEX = Regex("""https?://[^\s<>"'()]+""", RegexOption.IGNORE_CASE)

    fun extractUrls(text: String?): List<String> {
        if (text.isNullOrBlank()) return emptyList()
        return URL_REGEX.findAll(text)
            .map { it.value.trimEnd('.', ',', ';', '!', '?', ')', ']') }
            .filter { it.length > 10 }
            .distinct()
            .toList()
    }

    /** Just the links in copied [text], one per line; empty when it has none. */
    fun linksOnly(text: String?): String = extractUrls(text).joinToString("\n")
}

/** What kind of link it is, by the same rules as `fetch.rs` on the PC. */
object LinkRules {
    private val listWords = setOf("playlist", "playlists", "sets", "album", "showcase", "collections")

    private class Parts(val host: String, val path: List<String>, val query: List<String>)

    private fun parts(url: String): Parts {
        val rest = url.trim().substringBefore('#').substringAfter("://", "")
        val pieces = rest.substringBefore('?').split('/')
        return Parts(
            host = pieces.first().lowercase().removePrefix("www.").removePrefix("m."),
            path = pieces.drop(1).filter { it.isNotEmpty() },
            query = rest.substringAfter('?', "").split('&'),
        )
    }

    fun isChannel(url: String): Boolean {
        val p = parts(url)
        val first = p.path.firstOrNull().orEmpty()
        return when (p.host) {
            "youtube.com" -> (first.startsWith("@") && first.length > 1) || (first in setOf("channel", "c", "user") && p.path.size > 1)
            "tiktok.com" -> first.startsWith("@") && p.path.size == 1
            "twitch.tv", "vimeo.com" -> p.path.size == 2 && p.path[1] == "videos"
            else -> false
        }
    }

    private fun isPlaylist(p: Parts) = p.query.any { it.startsWith("list=") && it.length > 5 } || p.path.any { it in listWords }

    /** A channel or a playlist: something with several videos. */
    fun isCollection(url: String): Boolean = isChannel(url) || isPlaylist(parts(url))

    /** Worth asking the PC whether it is a page with pictures: it knows which sites have them. */
    fun mayBeGallery(url: String): Boolean =
        !isCollection(url) && parts(url).path.lastOrNull().orEmpty().substringAfterLast('.', "").lowercase() !in fileEndings

    private val fileEndings = setOf("mp4", "mkv", "webm", "mov", "m3u8", "mpd", "jpg", "jpeg", "png", "webp", "avif", "gif")

    /** What to call a link: links the PC found on a page say the file's name after a `#`. */
    fun label(url: String): String {
        val name = url.substringAfter("#upscaler-name=", "").substringBefore("&on=")
        return runCatching { URLDecoder.decode(name, StandardCharsets.UTF_8.name()) }.getOrDefault("").ifBlank { url }
    }

    /** Whether it also names one video, as YouTube's links do while a playlist plays. */
    fun namesOneVideo(url: String): Boolean {
        if (isChannel(url)) return false
        val p = parts(url)
        return !isPlaylist(p) || p.query.any { it.startsWith("v=") && it.length > 2 } || (p.host == "youtu.be" && p.path.isNotEmpty())
    }
}

object Formatters {
    fun bytes(n: Long): String {
        val units = arrayOf("B", "KB", "MB", "GB", "TB")
        var v = n.coerceAtLeast(0).toDouble()
        var idx = 0
        while (v >= 1000.0 && idx < units.lastIndex) {
            v /= 1000.0
            idx++
        }
        return if (idx == 0) "$n B" else String.format("%.1f %s", v, units[idx])
    }

    fun duration(seconds: Long): String {
        val s = seconds.coerceAtLeast(0)
        val h = s / 3600
        val m = (s / 60) % 60
        val rem = s % 60
        return if (h > 0) String.format("%d:%02d:%02d", h, m, rem) else String.format("%d:%02d", m, rem)
    }
}
