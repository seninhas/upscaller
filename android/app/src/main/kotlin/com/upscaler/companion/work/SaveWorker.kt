package com.upscaler.companion.work

import android.app.Notification
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.ui.PlayerActivity
import kotlinx.coroutines.CancellationException

/** Saves a finished file from the PC to the gallery, also after the app was left. */
class SaveWorker(appContext: Context, params: WorkerParameters) : CoroutineWorker(appContext, params) {
    override suspend fun doWork(): Result {
        val app = applicationContext as UpscalerApp
        val key = inputData.getString(KEY) ?: return Result.success()
        val name = inputData.getString(NAME).orEmpty().ifBlank { "upscaled" }
        val kind = inputData.getString(KIND)
        runCatching { setForeground(foregroundInfo(progress(name, -1))) }
        return try {
            if (!app.reachPc(wake = true)) error("The PC doesn't answer")
            var last = -1
            GallerySaver.save(applicationContext, name, kind) { out ->
                app.api.downloadFromLibrary(app.vault.current(), key, out) { done, total ->
                    val pct = if (total > 0) (done * 100 / total).toInt() else -1
                    if (pct != last) {
                        last = pct
                        runCatching { setForegroundAsync(foregroundInfo(progress(name, pct))) }
                    }
                }
            }
            tell(key, name, kind, "Saved to your gallery", name)
            Result.success()
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            app.diag.add("Saving failed: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
            tell(key, name, kind, "Not saved", e.message ?: "The file didn't arrive")
            Result.failure()
        }
    }

    private fun tell(key: String, name: String, kind: String?, title: String, text: String) {
        val open = PendingIntent.getActivity(
            applicationContext, "play$key".hashCode(), PlayerActivity.intent(applicationContext, key, name, kind),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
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
        private const val NAME = "name"
        private const val KIND = "kind"

        fun enqueue(context: Context, key: String, name: String, kind: String?) {
            val request = OneTimeWorkRequestBuilder<SaveWorker>()
                .setInputData(workDataOf(KEY to key, NAME to name, KIND to kind))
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
