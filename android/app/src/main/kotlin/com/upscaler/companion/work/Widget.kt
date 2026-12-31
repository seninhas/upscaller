package com.upscaler.companion.work

import android.app.PendingIntent
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProvider
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.view.View
import android.widget.RemoteViews
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.LibraryItem
import com.upscaler.companion.data.PcQueueItem
import com.upscaler.companion.ui.BubbleActivity
import com.upscaler.companion.ui.MainActivity
import com.upscaler.companion.ui.PlayerActivity
import com.upscaler.companion.ui.Route
import kotlinx.coroutines.CancellationException
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.text.DateFormat
import java.util.Date

/** What the home screen widget says. Kept, so that it can be drawn without the PC. */
data class WidgetState(
    /** What the PC does, or null when it does nothing. */
    val work: String? = null,
    val percent: Int? = null,
    val files: List<Entry> = emptyList(),
    /** When the PC last answered. */
    val atMs: Long = 0,
    val away: Boolean = false,
) {
    data class Entry(val key: String, val name: String, val kind: String?)

    fun withItems(items: Collection<PcQueueItem>, phoneTag: String, nowMs: Long): WidgetState {
        val busy = items.filter { Outcome.of(it.state) == Outcome.BUSY }
        val first = busy.maxByOrNull { it.fraction ?: -1f }
        // Another phone's items, and what was added at the PC, are no one's business here.
        val name = first?.takeIf { it.phone == phoneTag }?.name
        val more = if (busy.size > 1) " · ${busy.size - 1} more" else ""
        return copy(
            work = first?.let { (name ?: "Working") + more },
            percent = first?.fraction?.let { (it.coerceIn(0f, 1f) * 100).toInt() },
            atMs = nowMs,
            away = false,
        )
    }

    /** The newest finished ones, without any private work. */
    fun withLibrary(all: List<LibraryItem>): WidgetState =
        copy(files = all.filter { it.isReady && !it.adult && !it.isCubiculum }.take(FILES).map { Entry(it.key, it.name, it.kind) })

    fun toJson(): String = JSONObject()
        .put("work", work).put("percent", percent).put("at", atMs).put("away", away)
        .put("files", JSONArray().apply { files.forEach { put(JSONObject().put("key", it.key).put("name", it.name).put("kind", it.kind)) } })
        .toString()

    companion object {
        const val FILES = 3

        private fun JSONObject.text(name: String): String? = if (isNull(name)) null else optString(name)

        fun parse(raw: String?): WidgetState = runCatching {
            val o = JSONObject(raw ?: return WidgetState())
            val files = o.getJSONArray("files")
            WidgetState(
                work = o.text("work"),
                percent = if (o.isNull("percent")) null else o.getInt("percent"),
                files = (0 until files.length()).map { files.getJSONObject(it) }.map { Entry(it.getString("key"), it.getString("name"), it.text("kind")) },
                atMs = o.optLong("at"),
                away = o.optBoolean("away"),
            )
        }.getOrDefault(WidgetState())
    }
}

/** The home screen widget: how far the PC is, the newest finished files, and sending a copied link. */
class Widget : AppWidgetProvider() {
    override fun onUpdate(context: Context, manager: AppWidgetManager, ids: IntArray) {
        val app = context.applicationContext as UpscalerApp
        draw(app)
        WidgetWorker.enqueue(app)
    }

    companion object {
        private var progressAt = 0L
        private var finishedBefore = -1

        private fun ids(app: UpscalerApp): IntArray =
            AppWidgetManager.getInstance(app)?.getAppWidgetIds(ComponentName(app, Widget::class.java)) ?: IntArray(0)

        fun isPlaced(app: UpscalerApp): Boolean = ids(app).isNotEmpty()

        /** What the app hears from the PC anyway. Drawn every few seconds at most. */
        @Synchronized
        fun progress(app: UpscalerApp, items: Collection<PcQueueItem>) {
            val now = System.currentTimeMillis()
            val old = app.prefs.widget
            val new = old.withItems(items, app.prefs.phoneTag, now)
            val finished = items.count { Outcome.of(it.state) == Outcome.FINISHED }
            val changed = (old.work == null) != (new.work == null) || old.away || finished != finishedBefore
            if (!changed && now - progressAt in 0..3_000) return
            progressAt = now
            if (!isPlaced(app)) return
            app.prefs.widget = new
            draw(app)
            if (finished != finishedBefore) {
                finishedBefore = finished
                WidgetWorker.enqueue(app)
            }
        }

        fun thumbs(app: UpscalerApp) = File(app.cacheDir, "widget")

        private fun thumb(app: UpscalerApp, key: String): Bitmap? = runCatching { BitmapFactory.decodeFile(File(thumbs(app), "$key.png").path) }.getOrNull()

        private fun open(app: UpscalerApp, code: String, intent: Intent): PendingIntent = PendingIntent.getActivity(
            app, "widget$code".hashCode(), intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        fun draw(app: UpscalerApp) {
            val ids = ids(app)
            if (ids.isEmpty()) return
            val config = app.vault.current()
            val state = if (config.isPaired) app.prefs.widget else WidgetState()
            val hide = app.prefs.widgetHides.value
            val time = if (state.atMs > 0) DateFormat.getTimeInstance(DateFormat.SHORT).format(Date(state.atMs)) else null
            val views = RemoteViews(app.packageName, R.layout.widget)
            views.setTextViewText(
                R.id.widget_status,
                when {
                    !config.isPaired -> app.getString(R.string.widget_not_paired)
                    state.away -> app.getString(R.string.widget_away)
                    state.work == null -> app.getString(R.string.widget_idle)
                    hide -> app.getString(R.string.widget_working)
                    else -> state.work
                },
            )
            val percent = state.percent.takeIf { state.work != null && !state.away }
            views.setTextViewText(R.id.widget_time, listOfNotNull(percent?.let { "$it%" }, time).joinToString(" · "))
            views.setViewVisibility(R.id.widget_progress, if (percent != null) View.VISIBLE else View.GONE)
            views.setProgressBar(R.id.widget_progress, 100, percent ?: 0, false)
            ROWS.forEachIndexed { n, (row, picture, label) ->
                val file = state.files.getOrNull(n)
                views.setViewVisibility(row, if (file == null) View.GONE else View.VISIBLE)
                if (file == null) return@forEachIndexed
                val kind = if (file.kind == "image") R.string.widget_a_picture else R.string.widget_a_video
                views.setTextViewText(label, if (hide) app.getString(kind) else file.name)
                val shown = if (hide) null else thumb(app, file.key)
                if (shown != null) {
                    views.setImageViewBitmap(picture, shown)
                } else {
                    views.setImageViewResource(picture, if (file.kind == "image") R.drawable.ic_photo_library else R.drawable.ic_movie)
                }
                views.setOnClickPendingIntent(row, open(app, "file$n", PlayerActivity.intent(app, file.key, file.name, file.kind)))
            }
            views.setViewVisibility(R.id.widget_none, if (state.files.isEmpty()) View.VISIBLE else View.GONE)
            views.setOnClickPendingIntent(R.id.widget_head, open(app, "deck", MainActivity.intent(app, Route.Deck)))
            // Android lets only a window that is in front read what was copied, so this opens one.
            views.setOnClickPendingIntent(R.id.widget_send, open(app, "send", Intent(app, BubbleActivity::class.java)))
            AppWidgetManager.getInstance(app).updateAppWidget(ids, views)
        }

        private val ROWS = listOf(
            Triple(R.id.widget_row1, R.id.widget_picture1, R.id.widget_name1),
            Triple(R.id.widget_row2, R.id.widget_picture2, R.id.widget_name2),
            Triple(R.id.widget_row3, R.id.widget_picture3, R.id.widget_name3),
        )
    }
}

/** Asks the PC how it is, for the widget. */
class WidgetWorker(appContext: Context, params: WorkerParameters) : CoroutineWorker(appContext, params) {
    override suspend fun doWork(): Result {
        refresh(applicationContext as UpscalerApp)
        return Result.success()
    }

    companion object {
        /** The longer side of the small pictures, in pixels: a widget may only hold little. */
        private const val SIDE = 128

        fun enqueue(app: UpscalerApp) {
            if (!Widget.isPlaced(app)) return
            WorkManager.getInstance(app).enqueueUniqueWork("nuntius_widget", ExistingWorkPolicy.REPLACE, OneTimeWorkRequestBuilder<WidgetWorker>().build())
        }

        suspend fun refresh(app: UpscalerApp) {
            if (!Widget.isPlaced(app)) return
            val cfg = app.vault.current()
            try {
                if (!cfg.isPaired || !app.reachPc(wake = false)) {
                    app.prefs.widget = app.prefs.widget.copy(away = true)
                } else {
                    val now = app.vault.current()
                    val state = app.prefs.widget.withItems(app.api.items(now), app.prefs.phoneTag, System.currentTimeMillis())
                        .let { if (AppPrefs.LIBRARY in app.prefs.features.value) it.withLibrary(app.api.library(now)) else it }
                    pictures(app, state)
                    app.prefs.widget = state
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                app.prefs.widget = app.prefs.widget.copy(away = true)
            }
            Widget.draw(app)
        }

        private suspend fun pictures(app: UpscalerApp, state: WidgetState) {
            val folder = Widget.thumbs(app).apply { mkdirs() }
            val wanted = if (app.prefs.widgetHides.value) emptyList() else state.files
            folder.listFiles()?.filter { f -> wanted.none { "${it.key}.png" == f.name } }?.forEach { it.delete() }
            for (file in wanted) {
                val to = File(folder, "${file.key}.png")
                if (to.isFile) continue
                try {
                    val bytes = app.api.libraryThumbnail(app.vault.current(), file.key)
                    val full = BitmapFactory.decodeByteArray(bytes, 0, bytes.size) ?: continue
                    val scale = (SIDE.toFloat() / maxOf(full.width, full.height)).coerceAtMost(1f)
                    val small = Bitmap.createScaledBitmap(full, (full.width * scale).toInt().coerceAtLeast(1), (full.height * scale).toInt().coerceAtLeast(1), true)
                    to.outputStream().use { small.compress(Bitmap.CompressFormat.PNG, 100, it) }
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    // Then it has the sign for its kind instead.
                }
            }
        }
    }
}
