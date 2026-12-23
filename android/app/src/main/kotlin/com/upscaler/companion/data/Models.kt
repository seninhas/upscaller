package com.upscaler.companion.data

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

data class ServerConfig(
    val host: String = "",
    val port: Int = 7865,
    val token: String = "",
    val pcName: String = "Upscaler PC",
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

/** A finished item this phone sent, or a small copy of one. */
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
) {
    val isReady: Boolean get() = state == "ready"
    val isImage: Boolean get() = kind == "image"
}

/** The small copies the PC can make. */
enum class CopyPreset(val wire: String, val label: String) {
    PHONE("phone", "For phone and TV"),
    MB25("25mb", "Under 25 MB"),
    MB10("10mb", "Under 10 MB"),
}

data class PairingUri(
    val name: String,
    val host: String,
    val port: Int,
    val token: String,
) {
    companion object {
        fun parse(raw: String): PairingUri? {
            val trimmed = raw.trim()
            if (!trimmed.startsWith("upscaler://pair?")) return null
            val query = trimmed.substringAfter("upscaler://pair?")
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
            val name = params["name"]?.trim().takeUnless { it.isNullOrEmpty() } ?: "Upscaler PC"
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
