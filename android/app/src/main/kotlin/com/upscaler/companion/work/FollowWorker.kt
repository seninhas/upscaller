package com.upscaler.companion.work

import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.SystemClock
import androidx.core.app.NotificationCompat
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkInfo
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.LibraryItem
import com.upscaler.companion.data.PcQueueItem
import com.upscaler.companion.data.SentItemEntity
import com.upscaler.companion.ui.MainActivity
import com.upscaler.companion.ui.PlayerActivity
import com.upscaler.companion.ui.Route
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import java.util.concurrent.TimeUnit

/** What a state on the PC means to whoever sent the item. */
enum class Outcome {
    BUSY,

    /** Until someone presses Start. */
    WAITING,
    FINISHED,
    FAILED;

    companion object {
        fun of(state: String): Outcome = when (state) {
            "done" -> FINISHED
            "failed", "download_failed", "unusable" -> FAILED
            "ready" -> WAITING
            else -> BUSY
        }
    }
}

/**
 * Follows what this phone sent until the PC has finished it, then says so.
 *
 * While the PC is busy with it, this stays connected to the PC's live updates and shows a quiet
 * notification. Android allows that for six hours a day, and not when started in the background;
 * when foreground is unavailable or MainActivity already holds an active SSE stream, it performs
 * a fast one-shot check and exits cleanly instead of holding a redundant connection.
 */
class FollowWorker(appContext: Context, params: WorkerParameters) : CoroutineWorker(appContext, params) {
    private enum class End { ALL_DONE, NOTHING_MOVES, LOST }

    private val app = applicationContext as UpscalerApp
    private val dao = app.db.dao()
    private var shown = "" to 0L

    override suspend fun doWork(): Result {
        dao.forgetSentBefore(System.currentTimeMillis() - TimeUnit.DAYS.toMillis(7))
        if (dao.sent().isEmpty() || !app.vault.current().isPaired) return Result.success()

        // If MainActivity already holds an active foreground SSE stream, do a quick one-shot check and exit.
        if (app.foregroundDeckActive.get()) {
            val done = checkOnce()
            if (!done && dao.sent().isNotEmpty()) enqueue(applicationContext, later = true)
            return Result.success()
        }

        val mayStay = runCatching { setForeground(foregroundInfo(progress("Waiting for ${app.vault.current().pcName}…", null, null))) }.isSuccess
        // When background foreground-service start is denied, run a fast one-shot check instead of
        // holding an 8-minute background SSE stream with 5s timeout wakeups.
        val done = if (mayStay) follow() else checkOnce()
        if (!done && dao.sent().isNotEmpty()) enqueue(applicationContext, later = true)
        return Result.success()
    }

    /** Fast one-shot `/api/v1/items` check without holding an SSE socket open. */
    private suspend fun checkOnce(): Boolean {
        if (!app.reachPc(wake = false)) return false
        val items = try {
            app.api.items(app.vault.current())
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            return false
        }
        return settle(items, HashMap(), updateForeground = false) == End.ALL_DONE
    }

    /** True once nothing is left to follow; false when it is better to look again later. */
    private suspend fun follow(): Boolean {
        var lostAt: Long? = null
        while (true) {
            if (app.foregroundDeckActive.get()) return false
            val connectedAt = SystemClock.elapsedRealtime()
            when (watch()) {
                End.ALL_DONE -> return true
                End.NOTHING_MOVES -> return false
                End.LOST -> {}
            }
            if (app.foregroundDeckActive.get()) return false
            val now = SystemClock.elapsedRealtime()
            // A connection that held for a while means that the PC only just went away.
            if (lostAt == null || now - connectedAt > 60_000) lostAt = now
            if (now - lostAt > 5 * 60_000) return false
            show("No answer from ${app.vault.current().pcName}…", null)
            delay(if (app.reachPc(wake = false)) 2_000 else 10_000)
        }
    }

    private sealed interface Event {
        data class All(val items: List<PcQueueItem>) : Event
        data class One(val item: PcQueueItem) : Event
        data class Gone(val id: Long) : Event
        data object Lost : Event
    }

    private suspend fun watch(): End {
        val events = Channel<Event>(Channel.UNLIMITED)
        val source = app.api.subscribeEvents(
            cfg = app.vault.current(),
            onSnapshot = { events.trySend(Event.All(it)) },
            onUpdated = { events.trySend(Event.One(it)) },
            onRemoved = { events.trySend(Event.Gone(it)) },
            onOutbox = { tag -> if (tag == app.prefs.phoneTag) app.receiveNow() },
            onStateChanged = { connected -> if (!connected) events.trySend(Event.Lost) },
        ) ?: return End.LOST
        val items = LinkedHashMap<Long, PcQueueItem>()
        val missingSince = HashMap<String, Long>()
        var known = false
        try {
            while (true) {
                if (app.foregroundDeckActive.get()) return End.NOTHING_MOVES
                // Without news, look at the list again anyway: something may have been sent.
                var event = withTimeoutOrNull(5_000) { events.receive() }
                while (event != null) {
                    when (event) {
                        is Event.All -> {
                            items.clear()
                            event.items.associateByTo(items) { it.id }
                            known = true
                        }
                        is Event.One -> items[event.item.id] = event.item
                        is Event.Gone -> items.remove(event.id)
                        Event.Lost -> return End.LOST
                    }
                    event = events.tryReceive().getOrNull()
                }
                if (!known) continue
                Widget.progress(app, items.values)
                settle(items.values, missingSince, updateForeground = true)?.let { return it }
            }
        } finally {
            source.cancel()
        }
    }

    /** Tells what has finished and shows how the rest is doing. */
    private suspend fun settle(
        items: Collection<PcQueueItem>,
        missingSince: MutableMap<String, Long>,
        updateForeground: Boolean,
    ): End? {
        val busy = ArrayList<PcQueueItem>()
        var waiting = 0
        val missing = ArrayList<SentItemEntity>()
        for (row in dao.sent()) {
            val item = items.firstOrNull { it.key == row.itemKey }
            if (item == null) {
                missing += row
                continue
            }
            missingSince.remove(row.itemKey)
            when (Outcome.of(item.state)) {
                Outcome.BUSY -> busy += item
                Outcome.WAITING -> waiting++
                Outcome.FINISHED -> finished(row.itemKey, item.outputName ?: item.name, item.kind)
                Outcome.FAILED -> failed(row, item.error)
            }
        }
        if (missing.isNotEmpty()) lookFor(missing, missingSince)
        val left = dao.sent().size
        if (left == 0) return End.ALL_DONE
        if (busy.isEmpty() && waiting == left) return End.NOTHING_MOVES
        if (updateForeground) {
            busy.maxByOrNull { it.fraction ?: -1f }?.let { item ->
                val more = if (busy.size > 1) " · ${busy.size - 1} more" else ""
                show(item.stage.ifBlank { "Waiting its turn" } + more, item.fraction, item)
            }
        }
        return null
    }

    /**
     * Not in the PC's queue: finished before a restart, then it is in the library; or not taken
     * up yet; or removed by someone.
     */
    private suspend fun lookFor(missing: List<SentItemEntity>, since: MutableMap<String, Long>) {
        val now = SystemClock.elapsedRealtime()
        val fresh = missing.filter { it.itemKey !in since }
        fresh.forEach { since[it.itemKey] = now }
        val expired = missing.filter { now - (since[it.itemKey] ?: now) > 90_000 }
        if (fresh.isEmpty() && expired.isEmpty()) return
        val library = try {
            app.api.library(app.vault.current())
        } catch (e: CancellationException) {
            throw e
        } catch (e: ApiClient.PcException) {
            emptyList()
        } catch (e: Exception) {
            fresh.forEach { since.remove(it.itemKey) }
            return
        }
        for (row in missing) {
            val item: LibraryItem? = library.firstOrNull { it.key == row.itemKey }
            if (item != null) finished(row.itemKey, item.name, item.kind) else if (row in expired) dao.deleteSent(row.itemKey)
        }
    }

    private suspend fun finished(key: String, name: String, kind: String?) {
        dao.deleteSent(key)
        val autoSave = app.prefs.autoSave.value
        if (autoSave) SaveWorker.enqueue(applicationContext, key, name, kind, byUser = false)
        val open = PlayerActivity.intent(applicationContext, key, name, kind)
        val note = NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_DONE)
            .setSmallIcon(android.R.drawable.stat_sys_download_done)
            .setContentTitle("Finished")
            .setContentText(name)
            .setContentIntent(screen(key, MainActivity.intent(applicationContext, Route.Library)))
            .setAutoCancel(true)
            .addAction(0, if (kind == "image") "View" else "Play", screen("play$key", open))
        if (!autoSave) note.addAction(0, "Save", SaveReceiver.intent(applicationContext, key, name, kind))
        notify(applicationContext, key, note.build())
    }

    private suspend fun failed(row: SentItemEntity, error: String?) {
        dao.deleteSent(row.itemKey)
        // Someone stopped it: that is no news.
        if (error.equals("Cancelled", ignoreCase = true)) return
        val why = error ?: "Open the app to see why."
        notify(
            applicationContext,
            row.itemKey,
            NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_DONE)
                .setSmallIcon(android.R.drawable.stat_notify_error)
                .setContentTitle("Failed: ${row.name}")
                .setContentText(why)
                .setStyle(NotificationCompat.BigTextStyle().bigText(why))
                .setContentIntent(screen(row.itemKey, MainActivity.intent(applicationContext, Route.Deck)))
                .setAutoCancel(true)
                .build(),
        )
    }

    private fun screen(code: String, intent: Intent): PendingIntent = PendingIntent.getActivity(
        applicationContext, code.hashCode(), intent, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
    )

    /** At most once a second, and only when there is something new. */
    private fun show(text: String, fraction: Float?, item: PcQueueItem? = null) {
        val line = text + (fraction?.let { " · ${(it.coerceIn(0f, 1f) * 100).toInt()}%" } ?: "")
        val what = line + item?.key
        val now = SystemClock.elapsedRealtime()
        if (what == shown.first || now - shown.second < 1_000) return
        shown = what to now
        runCatching { setForegroundAsync(foregroundInfo(progress(line, fraction, item))) }
    }

    /** With the [item] it is about, so that it is clear what Cancel stops. */
    private fun progress(text: String, fraction: Float?, item: PcQueueItem?): Notification =
        NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_FOLLOW)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle(item?.name ?: "Your PC is working")
            .setContentText(text)
            .setContentIntent(screen("main", MainActivity.intent(applicationContext, Route.Deck)))
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setProgress(100, ((fraction ?: 0f) * 100).toInt(), fraction == null)
            .apply { item?.key?.let { addAction(0, "Cancel", CancelReceiver.onPc(applicationContext, it, item.name)) } }
            .build()

    private fun foregroundInfo(n: Notification): ForegroundInfo =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ForegroundInfo(UpscalerApp.NOTIF_FOLLOW, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            ForegroundInfo(UpscalerApp.NOTIF_FOLLOW, n)
        }

    companion object {
        private const val WORK = "upscaler_follow"
        private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

        /** One notification for each item, replaced as things go on. */
        fun notify(context: Context, key: String, n: Notification) {
            (context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager)
                .notify(key, UpscalerApp.NOTIF_DONE, n)
        }

        /**
         * Fast one-shot check used by [PushReceiver], [ShortFollowService], and
         * [RaiseToForegroundService] without opening a long-lived foreground SSE connection.
         * Returns `true` when all followed items have settled.
         */
        suspend fun checkOnceNow(app: UpscalerApp): Boolean {
            val dao = app.db.dao()
            if (dao.sent().isEmpty() || !app.vault.current().isPaired) return true
            if (!app.reachPc(wake = false)) return false
            val items = try {
                app.api.items(app.vault.current())
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                return false
            }
            val missing = ArrayList<SentItemEntity>()
            for (row in dao.sent()) {
                val item = items.firstOrNull { it.key == row.itemKey }
                if (item == null) {
                    missing += row
                    continue
                }
                when (Outcome.of(item.state)) {
                    Outcome.FINISHED -> postFinished(app, row.itemKey, item.outputName ?: item.name, item.kind)
                    Outcome.FAILED -> postFailed(app, row, item.error)
                    else -> {}
                }
            }
            if (missing.isNotEmpty()) {
                val library = runCatching { app.api.library(app.vault.current()) }.getOrDefault(emptyList())
                for (row in missing) {
                    val found = library.firstOrNull { it.key == row.itemKey }
                    if (found != null) postFinished(app, row.itemKey, found.name, found.kind)
                }
            }
            return dao.sent().isEmpty()
        }

        private suspend fun postFinished(app: UpscalerApp, key: String, name: String, kind: String?) {
            app.db.dao().deleteSent(key)
            val autoSave = app.prefs.autoSave.value
            if (autoSave) SaveWorker.enqueue(app, key, name, kind, byUser = false)
            val open = PlayerActivity.intent(app, key, name, kind)
            val mainIntent = PendingIntent.getActivity(
                app,
                key.hashCode(),
                MainActivity.intent(app, Route.Library),
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            val playIntent = PendingIntent.getActivity(
                app,
                "play$key".hashCode(),
                open,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            val note = NotificationCompat.Builder(app, UpscalerApp.CHANNEL_DONE)
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setContentTitle("Finished")
                .setContentText(name)
                .setContentIntent(mainIntent)
                .setAutoCancel(true)
                .addAction(0, if (kind == "image") "View" else "Play", playIntent)
            if (!autoSave) note.addAction(0, "Save", SaveReceiver.intent(app, key, name, kind))
            notify(app, key, note.build())
        }

        private suspend fun postFailed(app: UpscalerApp, row: SentItemEntity, error: String?) {
            app.db.dao().deleteSent(row.itemKey)
            if (error.equals("Cancelled", ignoreCase = true)) return
            val why = error ?: "Open the app to see why."
            val deckIntent = PendingIntent.getActivity(
                app,
                row.itemKey.hashCode(),
                MainActivity.intent(app, Route.Deck),
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            notify(
                app,
                row.itemKey,
                NotificationCompat.Builder(app, UpscalerApp.CHANNEL_DONE)
                    .setSmallIcon(android.R.drawable.stat_notify_error)
                    .setContentTitle("Failed: ${row.name}")
                    .setContentText(why)
                    .setStyle(NotificationCompat.BigTextStyle().bigText(why))
                    .setContentIntent(deckIntent)
                    .setAutoCancel(true)
                    .build(),
            )
        }

        fun enqueue(context: Context, later: Boolean = false) {
            val app = context.applicationContext as? UpscalerApp
            val wm = WorkManager.getInstance(context.applicationContext)
            val network = IngestWorker.preferredNetworkType(app)
            val request = OneTimeWorkRequestBuilder<FollowWorker>()
                .setConstraints(Constraints.Builder().setRequiredNetworkType(network).build())
                .setInitialDelay(if (later) 15 else 0, TimeUnit.MINUTES)
                .build()
            scope.launch {
                val running = wm.getWorkInfosForUniqueWorkFlow(WORK).first().any { it.state == WorkInfo.State.RUNNING }
                // The running one sees new items by itself, but it may be about to end.
                wm.enqueueUniqueWork(WORK, if (running) ExistingWorkPolicy.APPEND_OR_REPLACE else ExistingWorkPolicy.REPLACE, request)
            }
        }
    }
}
