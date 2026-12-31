package com.upscaler.companion.work

import android.app.Notification
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.StatFs
import android.os.SystemClock
import androidx.core.app.NotificationCompat
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.Parcel
import com.upscaler.companion.data.Received
import com.upscaler.companion.ui.MainActivity
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import java.util.concurrent.TimeUnit

/**
 * Fetches what the PC sent to this phone: at once when the PC says so, and otherwise every 15
 * minutes. Files go to the gallery or to Downloads, links and texts to a notification. A file goes
 * on where it stopped, and the PC is told of each thing that has arrived.
 */
class PostWorker(appContext: Context, params: WorkerParameters) : CoroutineWorker(appContext, params) {
    private val app = applicationContext as UpscalerApp

    override suspend fun doWork(): Result {
        val periodic = inputData.getBoolean(PERIODIC, false)
        if (!wanted(app)) {
            schedule(app)
            return Result.success()
        }
        // Nothing hurries: the next look is in 15 minutes.
        if (!app.reachPc(wake = false)) return Result.success()
        return try {
            fetch(app, files = false)
            fetch(app, files = true) { name, percent -> show(name, percent) }
            if (periodic) WidgetWorker.refresh(app)
            Result.success()
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            app.diag.add("Getting things from the PC failed: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
            if (!periodic && ApiClient.isLost(e) && runAttemptCount + 1 < TRIES) Result.retry() else Result.success()
        }
    }

    /** Files can take longer than Android lets work run unseen. In the background it may refuse. */
    private fun show(name: String, percent: Int) {
        val n: Notification = NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_SYNC)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle("Coming from ${app.vault.current().pcName}")
            .setContentText(name)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setProgress(100, percent.coerceAtLeast(0), percent < 0)
            .build()
        val info = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ForegroundInfo(UpscalerApp.NOTIF_POST, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            ForegroundInfo(UpscalerApp.NOTIF_POST, n)
        }
        runCatching { setForegroundAsync(info) }
    }

    companion object {
        private const val WORK = "nuntius_post"
        private const val PERIODIC_WORK = "nuntius_post_periodic"
        private const val PERIODIC = "periodic"
        private const val TRIES = 8
        private const val ROOM_LEFT = 100L * 1024 * 1024

        /** Two looks at the same time would fetch the same things. A link need not wait for a film. */
        private val small = Mutex()
        private val large = Mutex()

        private val phoneName: String =
            if (Build.MODEL.startsWith(Build.MANUFACTURER, ignoreCase = true)) Build.MODEL else "${Build.MANUFACTURER.replaceFirstChar(Char::uppercase)} ${Build.MODEL}"

        /** Whether the PC can send, this phone is paired with it, and the user wants it. */
        fun wanted(app: UpscalerApp): Boolean =
            app.vault.current().isPaired && AppPrefs.OUTBOX in app.prefs.features.value && app.prefs.receive.value

        /** Looks now, on a network that may be used for files. */
        fun enqueue(app: UpscalerApp) {
            if (!wanted(app)) return
            val request = OneTimeWorkRequestBuilder<PostWorker>()
                .setConstraints(Constraints.Builder().setRequiredNetworkType(IngestWorker.preferredNetworkType(app)).build())
                .setBackoffCriteria(BackoffPolicy.LINEAR, 15, TimeUnit.SECONDS)
                .build()
            // One that runs may have seen the list before this was on it.
            WorkManager.getInstance(app).enqueueUniqueWork(WORK, ExistingWorkPolicy.APPEND_OR_REPLACE, request)
        }

        /** Turns looking every 15 minutes, the shortest Android has, on or off as it should be. */
        fun schedule(app: UpscalerApp) {
            val work = WorkManager.getInstance(app)
            if (!wanted(app)) {
                work.cancelUniqueWork(PERIODIC_WORK)
                return
            }
            val request = PeriodicWorkRequestBuilder<PostWorker>(15, TimeUnit.MINUTES)
                .setInputData(workDataOf(PERIODIC to true))
                .setConstraints(Constraints.Builder().setRequiredNetworkType(IngestWorker.preferredNetworkType(app)).build())
                .build()
            work.enqueueUniquePeriodicWork(PERIODIC_WORK, ExistingPeriodicWorkPolicy.UPDATE, request)
        }

        /** Links and texts, for when there are just seconds. What fails is left to the next look. */
        suspend fun fetchSmall(app: UpscalerApp) {
            if (!wanted(app)) return
            try {
                fetch(app, files = false)
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
            }
        }

        private suspend fun fetch(app: UpscalerApp, files: Boolean, onFile: (name: String, percent: Int) -> Unit = { _, _ -> }) = (if (files) large else small).withLock {
            for (parcel in app.api.outbox(app.vault.current(), phoneName).filter { it.isFile == files }) {
                try {
                    // Here already, and only the word of it was lost.
                    if (!app.prefs.hasReceived(parcel.key)) {
                        val received = if (files) save(app, parcel, onFile) ?: continue else Received(parcel.key, parcel.kind, parcel.name, parcel.text, atMs = System.currentTimeMillis())
                        app.prefs.addReceived(received)
                        tell(app, received)
                    }
                    app.api.parcelArrived(app.vault.current(), parcel.key)
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    if (ApiClient.isLost(e)) throw e
                    app.diag.add("A file from the PC failed: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
                    problem(app, parcel, e.message ?: "It didn't arrive.")
                }
            }
        }

        private suspend fun save(app: UpscalerApp, parcel: Parcel, onFile: (String, Int) -> Unit): Received? {
            if (!GallerySaver.mayWrite(app)) {
                problem(app, parcel, "This app may not save to your phone yet. Open the app and tap Library, From PC, to allow it.")
                return null
            }
            val free = StatFs(Environment.getExternalStorageDirectory().path).availableBytes
            onFile(parcel.fileName, -1)
            var shown = 0L
            val saved = GallerySaver.saveWithUri(app, "post-${parcel.key}", parcel.fileName, GallerySaver.ANY_FILE) { to ->
                // Seen before it starts: filling the phone up first would help no one.
                val left = (parcel.bytes ?: 0) - (to.arrived()?.bytes ?: 0)
                check(left + ROOM_LEFT < free) { "This phone doesn't have enough free space for it. It will be tried again." }
                app.api.downloadParcel(app.vault.current(), parcel.key, to) { done, total ->
                    val now = SystemClock.elapsedRealtime()
                    if (total > 0 && now - shown >= 1_000) {
                        shown = now
                        onFile(parcel.fileName, ((done * 100) / total).toInt().coerceIn(0, 100))
                    }
                }
            }
            return Received(parcel.key, parcel.kind, parcel.name, uri = saved.uri?.toString(), mime = saved.mime, atMs = System.currentTimeMillis())
        }

        /** Opens the file or the web page. Null for a text, and for a file only a file manager finds. */
        fun openIntent(item: Received): Intent? = when {
            item.kind == Parcel.LINK && item.text != null && Parcel.mayOpen(item.text) -> Intent(Intent.ACTION_VIEW, Uri.parse(item.text))
            item.uri != null -> Intent(Intent.ACTION_VIEW).setDataAndType(Uri.parse(item.uri), item.mime).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            else -> null
        }?.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)

        fun copy(context: Context, item: Received) {
            context.getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText("From the PC", item.text ?: item.name))
        }

        private const val FLAGS = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE

        private fun tell(app: UpscalerApp, item: Received) {
            val pc = app.vault.current().pcName
            val intent = openIntent(item) ?: MainActivity.received(app)
            val text = item.text ?: item.name
            val note = NotificationCompat.Builder(app, UpscalerApp.CHANNEL_POST)
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setContentTitle(
                    when (item.kind) {
                        Parcel.LINK -> "Link from $pc"
                        Parcel.TEXT -> "Text from $pc"
                        else -> "File from $pc"
                    }
                )
                .setContentText(text)
                .setStyle(NotificationCompat.BigTextStyle().bigText(text.take(1_000)))
                .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
                .setContentIntent(PendingIntent.getActivity(app, "post${item.key}".hashCode(), intent, FLAGS))
                .setAutoCancel(true)
            if (item.text != null) note.addAction(0, "Copy", CopyReceiver.intent(app, item.key))
            FollowWorker.notify(app, item.key, note.build())
        }

        /** Said once for each file, not at every look. */
        private fun problem(app: UpscalerApp, parcel: Parcel, why: String) {
            if (!app.prefs.firstProblemWith(parcel.key)) return
            FollowWorker.notify(
                app,
                parcel.key,
                NotificationCompat.Builder(app, UpscalerApp.CHANNEL_POST)
                    .setSmallIcon(android.R.drawable.stat_notify_error)
                    .setContentTitle("Not received: ${parcel.name}")
                    .setContentText(why)
                    .setStyle(NotificationCompat.BigTextStyle().bigText(why))
                    .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
                    .setContentIntent(PendingIntent.getActivity(app, "post${parcel.key}".hashCode(), MainActivity.received(app), FLAGS))
                    .setAutoCancel(true)
                    .build(),
            )
        }
    }
}

/** The Copy button on a link or text from the PC. */
class CopyReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val app = context.applicationContext as UpscalerApp
        val item = app.prefs.received.value.firstOrNull { it.key == intent.getStringExtra("key") } ?: return
        runCatching { PostWorker.copy(app, item) }
    }

    companion object {
        fun intent(context: Context, key: String): PendingIntent = PendingIntent.getBroadcast(
            context,
            "copy$key".hashCode(),
            Intent(context, CopyReceiver::class.java).putExtra("key", key),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }
}
