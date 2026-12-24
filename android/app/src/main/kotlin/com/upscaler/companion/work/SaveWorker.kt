package com.upscaler.companion.work

import android.app.Notification
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.ui.LibraryActivity
import com.upscaler.companion.ui.PlayerActivity
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import java.io.IOException
import java.util.concurrent.TimeUnit

/** Saves a finished file from the PC to the gallery, also after the app was left. */
class SaveWorker(appContext: Context, params: WorkerParameters) : CoroutineWorker(appContext, params) {
    override suspend fun doWork(): Result {
        val app = applicationContext as UpscalerApp
        val key = inputData.getString(KEY) ?: return Result.success()
        val name = inputData.getString(NAME).orEmpty().ifBlank { "upscaled" }
        val kind = inputData.getString(KIND)
        if (!GallerySaver.mayWrite(applicationContext)) {
            // Only a screen can ask for it, and there this file waits.
            val library = PendingIntent.getActivity(
                applicationContext, "library$key".hashCode(), Intent(applicationContext, LibraryActivity::class.java),
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            tell(key, "Not saved", "This app may not save to your phone yet. Tap SAVE in the library to allow it.", library)
            return Result.failure()
        }
        val play = PendingIntent.getActivity(
            applicationContext, "play$key".hashCode(), PlayerActivity.intent(applicationContext, key, name, kind),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        runCatching { setForeground(foregroundInfo(progress(name, -1))) }
        return try {
            // Woken for the tap only, not again and again.
            if (!app.reachPc(wake = runAttemptCount == 0)) throw IOException("Your PC doesn't answer")
            var last = -1
            turns.withPermit {
                GallerySaver.save(applicationContext, key, name, kind) { to ->
                    app.api.downloadFromLibrary(app.vault.current(), key, to) { done, total ->
                        val pct = if (total > 0) (done * 100 / total).toInt() else -1
                        if (pct != last) {
                            last = pct
                            runCatching { setForegroundAsync(foregroundInfo(progress(name, pct))) }
                        }
                    }
                }
            }
            tell(key, "Saved to your gallery", name, play)
            Result.success()
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            app.diag.add("Saving failed: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
            val lost = ApiClient.isLost(e)
            if (lost && runAttemptCount + 1 < TRIES) return Result.retry()
            tell(key, "Not saved", if (lost) "The connection to your PC was lost. Save it again to go on where it stopped." else e.message ?: "The file didn't arrive", play)
            Result.failure()
        }
    }

    private fun tell(key: String, title: String, text: String, open: PendingIntent) {
        FollowWorker.notify(
            applicationContext,
            key,
            NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_DONE)
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setContentTitle(title)
                .setContentText(text)
                .setContentIntent(open)
                .setAutoCancel(true)
                .setOnlyAlertOnce(true)
                .build(),
        )
    }

    private fun progress(name: String, percent: Int): Notification =
        NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_SYNC)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle("Saving to your gallery")
            .setContentText(name)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setProgress(100, percent.coerceAtLeast(0), percent < 0)
            .build()

    private fun foregroundInfo(n: Notification): ForegroundInfo {
        val id = 5000 + (inputData.getString(KEY).hashCode() and 0xFFF)
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ForegroundInfo(id, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            ForegroundInfo(id, n)
        }
    }

    companion object {
        private const val KEY = "key"

        /** Many can be saved with one tap. All at once, each would crawl. */
        private val turns = Semaphore(2)

        /** With growing pauses in between, about seven minutes in all. */
        private const val TRIES = 8
        private const val NAME = "name"
        private const val KIND = "kind"

        fun enqueue(context: Context, key: String, name: String, kind: String?) {
            val request = OneTimeWorkRequestBuilder<SaveWorker>()
                .setInputData(workDataOf(KEY to key, NAME to name, KIND to kind))
                .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
                .setBackoffCriteria(BackoffPolicy.LINEAR, 15, TimeUnit.SECONDS)
                .build()
            WorkManager.getInstance(context.applicationContext).enqueueUniqueWork("upscaler_save_$key", ExistingWorkPolicy.KEEP, request)
        }
    }
}

/** The Save button of a notification. */
class SaveReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        SaveWorker.enqueue(context, intent.getStringExtra("key") ?: return, intent.getStringExtra("name").orEmpty(), intent.getStringExtra("kind"))
    }

    companion object {
        fun intent(context: Context, key: String, name: String, kind: String?): PendingIntent = PendingIntent.getBroadcast(
            context,
            "save$key".hashCode(),
            Intent(context, SaveReceiver::class.java).putExtra("key", key).putExtra("name", name).putExtra("kind", kind),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }
}
