package com.upscaler.companion.data

import android.content.Context
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * A short diary of what the bubble and the sync jobs did, for the phone check. Never holds links:
 * [hideLinks] takes out any that an error message brings along.
 */
class DiagLog(context: Context) {
    private val dir = context.applicationContext.filesDir
    private val file = File(dir, "diag.log")
    private val crash = File(dir, "last_crash.txt")

    @Synchronized
    fun add(event: String) {
        runCatching {
            val kept = lines().takeLast(MAX_LINES - 1)
            val stamp = SimpleDateFormat("MM-dd HH:mm:ss", Locale.US).format(Date())
            file.writeText((kept + "$stamp ${hideLinks(event).replace('\n', ' ').take(300)}").joinToString("\n"))
        }
    }

    @Synchronized
    fun lines(): List<String> = runCatching { file.readLines().filter { it.isNotBlank() } }.getOrDefault(emptyList())

    fun lastCrash(): String? = runCatching { crash.readText() }.getOrNull()?.takeIf { it.isNotBlank() }

    /** Notes a crash before the app goes down with it. */
    fun watchCrashes() {
        val next = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, e ->
            add("Crashed: ${e.javaClass.simpleName}")
            runCatching { crash.writeText(hideLinks("${Date()}\n${e.stackTraceToString()}").take(4000)) }
            next?.uncaughtException(thread, e)
        }
    }

    companion object {
        private const val MAX_LINES = 120
        private val LINK = Regex("""https?://\S+""", RegexOption.IGNORE_CASE)

        fun hideLinks(text: String): String = LINK.replace(text, "[link]")
    }
}
