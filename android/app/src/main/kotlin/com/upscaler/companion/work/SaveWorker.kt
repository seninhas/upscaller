package com.upscaler.companion.work

import android.app.Notification
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.SystemClock
import androidx.core.app.NotificationCompat
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkInfo
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.ui.MainActivity
import com.upscaler.companion.ui.PlayerActivity
import com.upscaler.companion.ui.Route
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import java.io.IOException
import java.util.concurrent.TimeUnit

/** Saves a finished file from the PC to the gallery, also after the app was left. */
class SaveWorker(appContext: Context, params: WorkerParameters) : CoroutineWorker(appContext, params) {
    override suspend fun doWork(): Result {
        val app = applicationContext as UpscalerApp
        val key = inputData.getString(KEY)
        val itemId = inputData.getLong(ITEM_ID, -1L)
        if (key == null && itemId < 0L) return Result.success()

        val workKey = key ?: queueKey(itemId)
        val name = inputData.getString(NAME).orEmpty().ifBlank { "upscaled" }
        val kind = inputData.getString(KIND)
        val byUser = inputData.getBoolean(BY_USER, false)
        val includePrivate = inputData.getBoolean(PRIVATE, false)

        if (!TransferCoordinator.tryAcquire(workKey)) return Result.success()
        try {
            if (!GallerySaver.mayWrite(applicationContext)) {
                // Only a screen can ask for it, and there this file waits.
                val openIntent = if (key != null) {
                    MainActivity.intent(applicationContext, Route.Library)
                } else {
                    MainActivity.intent(applicationContext, Route.Deck)
                }
                val open = PendingIntent.getActivity(
                    applicationContext, "library$workKey".hashCode(), openIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
                tell(workKey, "Not saved", "This app may not save to your phone yet. Tap SAVE in the app to allow it.", open)
                return Result.failure()
            }

            val fallbackIntent = if (includePrivate) {
                MainActivity.intent(applicationContext, Route.Library)
            } else if (key != null) {
                PlayerActivity.intent(applicationContext, key, name, kind)
            } else {
                MainActivity.intent(applicationContext, Route.Deck)
            }
            val fallbackPending = PendingIntent.getActivity(
                applicationContext, "play$workKey".hashCode(), fallbackIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            runCatching { setForeground(foregroundInfo(workKey, progress(name, -1))) }
            return try {
                // Woken for an explicit user tap only, not again and again.
                if (!app.reachPc(wake = byUser && runAttemptCount == 0)) throw IOException("Your PC doesn't answer")
                var lastPct = -1
                var lastUpdateMs = 0L
                val saved = turns.withPermit {
                    GallerySaver.saveWithUri(applicationContext, workKey, name, kind) { to ->
                        val onProgress: (Long, Long) -> Unit = { done, total ->
                            val pct = if (total > 0) ((done * 100) / total).toInt().coerceIn(0, 100) else -1
                            val now = SystemClock.elapsedRealtime()
                            if (pct != lastPct && (pct == 100 || lastPct < 0 || (pct - lastPct >= 5 && now - lastUpdateMs >= 500))) {
                                lastPct = pct
                                lastUpdateMs = now
                                runCatching { setForegroundAsync(foregroundInfo(workKey, progress(name, pct))) }
                            }
                        }
                        if (key != null) {
                            app.api.downloadFromLibrary(
                                cfg = app.vault.current(),
                                key = key,
                                to = to,
                                onProgress = onProgress,
                                includePrivate = includePrivate || app.privateGalleryUnlocked.get(),
                            )
                        } else {
                            app.api.downloadOutput(app.vault.current(), itemId, to, onProgress)
                        }
                    }
                }
                val donePending = if (includePrivate && saved.uri != null) {
                    val viewIntent = Intent(Intent.ACTION_VIEW)
                        .setDataAndType(saved.uri, saved.mime)
                        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    PendingIntent.getActivity(
                        applicationContext, "saved$workKey".hashCode(), viewIntent,
                        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                    )
                } else {
                    fallbackPending
                }
                tell(workKey, "Saved to your gallery", name, donePending)
                Result.success()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                app.diag.add("Saving failed: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
                val lost = ApiClient.isLost(e)
                if (lost && runAttemptCount + 1 < TRIES) return Result.retry()
                tell(workKey, "Not saved", if (lost) "The connection to your PC was lost. Save it again to go on where it stopped." else e.message ?: "The file didn't arrive", fallbackPending)
                Result.failure()
            }
        } finally {
            TransferCoordinator.release(workKey)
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

    private fun foregroundInfo(workKey: String, n: Notification): ForegroundInfo {
        val id = UpscalerApp.NOTIF_SAVE_BASE + (workKey.hashCode() and 0xFFF)
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ForegroundInfo(id, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            ForegroundInfo(id, n)
        }
    }

    companion object {
        const val TAG = "upscaler_save"
        private const val KEY_TAG_PREFIX = "upscaler_save_key:"
        private const val KEY = "key"
        private const val ITEM_ID = "item_id"
        private const val NAME = "name"
        private const val KIND = "kind"
        private const val BY_USER = "by_user"
        private const val PRIVATE = "private"

        /** Many can be saved with one tap. All at once, each would crawl. */
        private val turns = Semaphore(2)

        /** With growing pauses in between, about seven minutes in all. */
        private const val TRIES = 8

        fun queueKey(itemId: Long): String = "item-$itemId"

        fun keyTag(key: String): String = "$KEY_TAG_PREFIX$key"

        fun extractKey(info: WorkInfo): String? =
            info.tags.firstOrNull { it.startsWith(KEY_TAG_PREFIX) }?.removePrefix(KEY_TAG_PREFIX)

        /**
         * Enqueues a library file save. Explicit visible user taps on API 34+ dispatch via UIDT
         * first with clean WorkManager fallback.
         */
        fun enqueue(
            context: Context,
            key: String,
            name: String,
            kind: String?,
            byUser: Boolean = false,
            includePrivate: Boolean = false,
        ) {
            if (byUser && Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE &&
                UidtTransferJobService.tryScheduleSave(context, key, -1L, name, kind, includePrivate)
            ) {
                return
            }
            enqueueWorkManagerOnly(context, key, -1L, name, kind, byUser, includePrivate)
        }

        /** Enqueues a PC queue output save (for items without a phone library key). */
        fun enqueueQueueItem(context: Context, itemId: Long, name: String, kind: String?, byUser: Boolean = true) {
            if (byUser && Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE &&
                UidtTransferJobService.tryScheduleSave(context, null, itemId, name, kind, includePrivate = false)
            ) {
                return
            }
            enqueueWorkManagerOnly(context, null, itemId, name, kind, byUser, includePrivate = false)
        }

        internal fun enqueueWorkManagerOnly(
            context: Context,
            key: String?,
            itemId: Long,
            name: String,
            kind: String?,
            byUser: Boolean,
            includePrivate: Boolean,
        ) {
            val app = context.applicationContext as? UpscalerApp
            val workKey = key ?: queueKey(itemId)
            val network = if (byUser) NetworkType.CONNECTED else IngestWorker.preferredNetworkType(app)
            val data = if (key != null) {
                workDataOf(KEY to key, NAME to name, KIND to kind, BY_USER to byUser, PRIVATE to includePrivate)
            } else {
                workDataOf(ITEM_ID to itemId, NAME to name, KIND to kind, BY_USER to byUser)
            }
            val request = OneTimeWorkRequestBuilder<SaveWorker>()
                .addTag(TAG)
                .addTag(keyTag(workKey))
                .setInputData(data)
                .setConstraints(Constraints.Builder().setRequiredNetworkType(network).build())
                .setBackoffCriteria(BackoffPolicy.LINEAR, 15, TimeUnit.SECONDS)
                .build()
            WorkManager.getInstance(context.applicationContext)
                .enqueueUniqueWork("upscaler_save_$workKey", ExistingWorkPolicy.KEEP, request)
        }
    }
}

/** The Save button of a notification. */
class SaveReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        SaveWorker.enqueue(
            context = context,
            key = intent.getStringExtra("key") ?: return,
            name = intent.getStringExtra("name").orEmpty(),
            kind = intent.getStringExtra("kind"),
            byUser = true,
        )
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
