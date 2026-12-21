package com.upscaler.companion.work

import android.app.Notification
import android.content.Context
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
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PendingIngestEntity
import java.io.File
import java.util.concurrent.TimeUnit

/**
 * Drains the dual offline queue (queued URL links + staged local images/videos) over Wi-Fi LAN
 * once the paired Windows Upscaler PC (or its low-energy background daemon) is reachable.
 *
 * Uses WorkManager with [NetworkType.UNMETERED] (Wi-Fi) and exponential backoff so items
 * queued while away from home automatically flush when the phone reconnects to home Wi-Fi.
 */
class IngestWorker(
    appContext: Context,
    params: WorkerParameters,
) : CoroutineWorker(appContext, params) {

    override suspend fun doWork(): Result {
        val app = applicationContext as UpscalerApp
        val dao = app.db.dao()
        val pending = dao.getAll()
        if (pending.isEmpty()) return Result.success()

        val cfg = app.vault.current()
        if (!cfg.isPaired) return Result.success()

        // Fast LAN reachability check before attempting uploads; retry quietly if PC is asleep/away.
        if (!app.api.ping(cfg)) {
            return Result.retry()
        }

        setForegroundSafely(buildNotification("Syncing ${pending.size} item(s) to ${cfg.pcName}…", -1))

        var hadTransientFailure = false
        for ((index, item) in pending.withIndex()) {
            if (isStopped) return Result.retry()
            val label = "(${index + 1}/${pending.size}) ${item.displayName}"
            try {
                if (item.isLink) {
                    val url = item.url ?: continue
                    setForegroundSafely(buildNotification("Sending link $label", -1))
                    app.api.ingestLink(cfg, url, item.mode)
                    dao.deleteById(item.id)
                } else if (item.isMedia) {
                    val path = item.stagedPath
                    val file = if (path != null) File(path) else null
                    if (file == null || !file.isFile) {
                        dao.deleteById(item.id)
                        continue
                    }
                    var lastPct = -1
                    app.api.ingestFile(cfg, file, item.displayName, item.mode) { sent, total ->
                        val pct = if (total > 0) ((sent * 100) / total).toInt().coerceIn(0, 100) else -1
                        if (pct != lastPct && (pct % 5 == 0 || pct == 100)) {
                            lastPct = pct
                            setForegroundSafelyBlocking(
                                buildNotification(
                                    "Uploading $label (${Formatters.bytes(sent)} / ${Formatters.bytes(total)})",
                                    pct
                                )
                            )
                        }
                    }
                    MediaStager.deleteStagedFile(item)
                    dao.deleteById(item.id)
                }
            } catch (sec: SecurityException) {
                dao.recordFailure(item.id, sec.message ?: "Blocked non-LAN host")
                return Result.failure()
            } catch (e: Exception) {
                dao.recordFailure(item.id, e.message ?: "Upload failed")
                hadTransientFailure = true
                // If PC dropped off the network mid-sync, stop and let WorkManager retry on Wi-Fi.
                if (!app.api.ping(cfg)) {
                    return Result.retry()
                }
            }
        }

        return if (hadTransientFailure) Result.retry() else Result.success()
    }

    private suspend fun setForegroundSafely(notification: Notification) {
        runCatching { setForeground(foregroundInfo(notification)) }
    }

    private fun setForegroundSafelyBlocking(notification: Notification) {
        runCatching { setForegroundAsync(foregroundInfo(notification)) }
    }

    private fun foregroundInfo(notification: Notification): ForegroundInfo =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ForegroundInfo(NOTIF_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            ForegroundInfo(NOTIF_ID, notification)
        }

    private fun buildNotification(text: String, percent: Int): Notification =
        NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_SYNC)
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle("Upscaler Companion")
            .setContentText(text)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .apply {
                if (percent in 0..100) setProgress(100, percent, false)
                else setProgress(0, 0, true)
            }
            .build()

    companion object {
        private const val UNIQUE_WORK = "upscaler_wifi_ingest_sync"
        private const val NOTIF_ID = 4101

        fun enqueue(context: Context) {
            val constraints = Constraints.Builder()
                .setRequiredNetworkType(NetworkType.UNMETERED)
                .build()
            val req = OneTimeWorkRequestBuilder<IngestWorker>()
                .setConstraints(constraints)
                .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, 15, TimeUnit.SECONDS)
                .build()
            WorkManager.getInstance(context.applicationContext)
                .enqueueUniqueWork(UNIQUE_WORK, ExistingWorkPolicy.REPLACE, req)
        }
    }
}
