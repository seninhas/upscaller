package com.upscaler.companion.data

import org.json.JSONArray
import org.json.JSONObject

enum class CheckStatus { FAIL, WARN, OK, INFO }

data class Check(val title: String, val status: CheckStatus, val detail: String = "")

/** What the phone found out about itself. Matches `src/report.rs` on the PC. */
data class PhoneReport(
    val device: String,
    val android: String,
    val appVersion: String,
    val madeAt: String,
    val checks: List<Check>,
    val log: List<String>,
) {
    fun toJson(): String = JSONObject()
        .put("device", device)
        .put("android", android)
        .put("app_version", appVersion)
        .put("made_at", madeAt)
        .put("checks", JSONArray(checks.map {
            JSONObject()
                .put("title", it.title)
                .put("status", it.status.name.lowercase())
                .put("detail", DiagLog.hideLinks(it.detail))
        }))
        .put("log", JSONArray(log.map(DiagLog::hideLinks)))
        .toString()

    fun toText(): String = buildString {
        appendLine("Upscaler phone check")
        appendLine("$device | $android | app $appVersion | $madeAt")
        appendLine()
        checks.forEach { appendLine("[${it.status}] ${it.title}: ${it.detail}") }
        if (log.isNotEmpty()) appendLine("\nRecent events")
        log.forEach(::appendLine)
    }.let(DiagLog::hideLinks)
}
