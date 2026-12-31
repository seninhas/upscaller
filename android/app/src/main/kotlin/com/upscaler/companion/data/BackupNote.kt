package com.upscaler.companion.data

import org.json.JSONObject

/** How far the photo backup is. */
data class BackupNote(
    val done: Int = 0,
    val left: Int = 0,
    /** Files that the PC or the phone refused for good. */
    val refused: Int = 0,
    /** When a round last came to its end. */
    val finishedMs: Long = 0,
    /** Why it stopped, if something is wrong. */
    val problem: String? = null,
) {
    fun toJson(): String = JSONObject()
        .put("done", done).put("left", left).put("refused", refused).put("finished", finishedMs).put("problem", problem).toString()

    companion object {
        fun parse(raw: String?): BackupNote = runCatching {
            val o = JSONObject(raw!!)
            BackupNote(o.optInt("done"), o.optInt("left"), o.optInt("refused"), o.optLong("finished"), o.optString("problem").takeIf { it.isNotBlank() })
        }.getOrDefault(BackupNote())
    }
}
