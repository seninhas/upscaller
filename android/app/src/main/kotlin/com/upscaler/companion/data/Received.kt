package com.upscaler.companion.data

import org.json.JSONArray
import org.json.JSONObject

/** Something the PC has waiting for this phone. */
data class Parcel(
    val key: String,
    val kind: String,
    val name: String,
    /** The link, or the text. */
    val text: String?,
    val bytes: Long?,
) {
    val isFile: Boolean get() = kind == FILE

    /** The name the PC gives, without anything that would lead into another folder. */
    val fileName: String
        get() = name.map { if (it in "\\/:*?\"<>|" || it.isISOControl()) '_' else it }.joinToString("").trim().trimStart('.').ifBlank { "file" }

    companion object {
        const val FILE = "file"
        const val LINK = "link"
        const val TEXT = "text"

        /** Null for something that this version doesn't know, which stays on the PC until one does. */
        fun parse(o: JSONObject): Parcel? {
            val kind = o.optString("kind")
            val text = if (o.isNull("text")) null else o.optString("text").takeIf { it.isNotBlank() }
            if (kind !in setOf(FILE, LINK, TEXT) || (kind != FILE && text == null)) return null
            return Parcel(
                key = o.optString("key").takeIf { it.isNotBlank() } ?: return null,
                kind = kind,
                name = o.optString("name"),
                text = text,
                bytes = if (o.has("bytes")) o.optLong("bytes") else null,
            )
        }

        /** Only web pages are opened: any other address could start something in another app. */
        fun mayOpen(link: String): Boolean = link.startsWith("https://", ignoreCase = true) || link.startsWith("http://", ignoreCase = true)
    }
}

/** Something that came from the PC, as the app lists it. */
data class Received(
    val key: String,
    val kind: String,
    val name: String,
    val text: String? = null,
    /** Where the file is, from Android 10 on. */
    val uri: String? = null,
    val mime: String? = null,
    val atMs: Long = 0,
) {
    fun toJson(): JSONObject = JSONObject()
        .put("key", key).put("kind", kind).put("name", name).put("text", text).put("uri", uri).put("mime", mime).put("at", atMs)

    companion object {
        const val KEPT = 50

        private fun JSONObject.text(name: String): String? = if (isNull(name)) null else optString(name)

        fun list(raw: String?): List<Received> = runCatching {
            val all = JSONArray(raw ?: return emptyList())
            (0 until all.length()).map { all.getJSONObject(it) }.map { o ->
                Received(o.getString("key"), o.getString("kind"), o.getString("name"), o.text("text"), o.text("uri"), o.text("mime"), o.optLong("at"))
            }
        }.getOrDefault(emptyList())

        /** [new] first, in place of what it had under the same key. */
        fun add(all: List<Received>, new: Received): List<Received> = (listOf(new) + all.filter { it.key != new.key }).take(KEPT)

        fun encode(all: List<Received>): String = JSONArray().apply { all.forEach { put(it.toJson()) } }.toString()
    }
}
