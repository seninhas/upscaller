package com.upscaler.companion.work

import android.app.Notification
import android.app.PendingIntent
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.NetworkRequest
import android.os.Build
import android.os.PersistableBundle
import android.os.SystemClock
import androidx.annotation.RequiresApi
import androidx.core.app.NotificationCompat
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PendingIngestEntity
import com.upscaler.companion.data.SentItemEntity
import com.upscaler.companion.data.VideoPreTrimmer
import com.upscaler.companion.ui.MainActivity
import com.upscaler.companion.ui.PlayerActivity
import com.upscaler.companion.ui.Route
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.io.IOException
import java.util.concurrent.ConcurrentHashMap

/**
 * Android 14+ (API 34+) User-Initiated Data Transfer (UIDT) [JobService].
 *
 * Dispatched when the user explicitly initiates a send or save while the app is visible, avoiding
 * Android 14–16's 6-hour/24h `dataSync` foreground service quota. Intentionally builds a bare
 * `NetworkRequest.Builder().build()` (omitting `NET_CAPABILITY_NOT_METERED` and
 * `NET_CAPABILITY_INTERNET`) so local RFC-1918 LAN and Tailscale VPN links work seamlessly, while
 * re-checking [com.upscaler.companion.data.PhysicalUnmeteredTracker] before every 64 MiB chunk.
 */
@RequiresApi(Build.VERSION_CODES.UPSIDE_DOWN_CAKE)
class UidtTransferJobService : JobService() {
    private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val activeJobs = ConcurrentHashMap<Int, Job>()

    override fun onStartJob(params: JobParameters): Boolean {
        val app = applicationContext as UpscalerApp
        val extras = params.extras
        val action = extras.getString(EXTRA_ACTION) ?: return false

        val jobId = params.jobId
        val notifId = notifIdFor(params)
        val initialTitle = extras.getString(EXTRA_NAME)?.takeIf { it.isNotBlank() } ?: "Nuntius transfer"
        val initialNotif = buildProgressNotification(
            title = initialTitle,
            text = if (action == ACTION_SAVE) "Saving from ${app.vault.current().pcName}…" else "Uploading to ${app.vault.current().pcName}…",
            percent = -1,
            upload = action == ACTION_UPLOAD,
        )
        runCatching {
            setNotification(params, notifId, initialNotif, JOB_END_NOTIFICATION_POLICY_DETACH)
        }

        val job = serviceScope.launch {
            var shouldReschedule = false
            try {
                shouldReschedule = when (action) {
                    ACTION_UPLOAD -> runUpload(app, params, notifId)
                    ACTION_SAVE -> runSave(app, params, notifId)
                    else -> false
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                app.diag.add("UIDT transfer error: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
                shouldReschedule = false
            } finally {
                activeJobs.remove(jobId)
                jobFinished(params, shouldReschedule)
            }
        }
        activeJobs[jobId] = job
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        activeJobs.remove(params.jobId)?.cancel()
        val app = applicationContext as UpscalerApp
        val action = params.extras.getString(EXTRA_ACTION)
        // Hand off unfinished work to WorkManager fallback cleanly.
        if (action == ACTION_UPLOAD) {
            val kindName = params.extras.getString(EXTRA_KIND)
            val kind = IngestWorker.Kind.entries.firstOrNull { it.name == kindName } ?: IngestWorker.Kind.FILES
            IngestWorker.enqueueWorkManagerOnly(app, kind, byUser = false)
        }
        return false
    }

    private suspend fun runUpload(app: UpscalerApp, params: JobParameters, notifId: Int): Boolean {
        val kindName = params.extras.getString(EXTRA_KIND)
        val kind = IngestWorker.Kind.entries.firstOrNull { it.name == kindName } ?: IngestWorker.Kind.FILES
        val dao = app.db.dao()
        val pending = dao.getPendingByKind(kind.entityKind)
        if (pending.isEmpty() || !app.vault.current().isPaired) return false

        if (!app.reachPc(wake = true) {
                updateNotification(params, notifId, buildProgressNotification("Nuntius", "Waking ${app.vault.current().pcName}…", -1, upload = true))
            }
        ) {
            IngestWorker.enqueueWorkManagerOnly(app, kind, byUser = false)
            return false
        }

        val cfg = app.vault.current()
        if (kind == IngestWorker.Kind.FILES) runCatching { app.health(cfg) }
        val resume = AppPrefs.RESUME in app.prefs.features.value

        var hadTransient = false
        for ((index, item) in pending.withIndex()) {
            if (!TransferCoordinator.tryAcquire(item.itemKey)) continue
            try {
                val place = "${index + 1} of ${pending.size}"
                if (item.isLink) {
                    val url = item.url ?: continue
                    updateNotification(params, notifId, buildProgressNotification(item.displayName, "Sending link $place", -1, upload = true))
                    withContext(NonCancellable) {
                        val taken = app.api.ingestLink(cfg, url, item.mode, item.itemKey, item.wish, presetId = item.presetId)
                        dao.deleteById(item.id)
                        val key = taken.key?.takeIf { taken.phone == app.prefs.phoneTag }
                        if (key != null) app.follow(listOf(SentItemEntity(key, item.displayName)))
                    }
                    app.linkSent.tryEmit(Unit)
                } else {
                    val file = item.stagedPath?.let(::File)
                    val maskFile = item.maskPath?.let(::File)
                    val request = item.request?.takeIf { item.isMake }
                    val refFiles = if (request != null) item.refPaths().map(::File) else emptyList()
                    if (
                        (if (request == null) file == null || !file.isFile else file?.isFile == false) ||
                        (request != null && maskFile != null && !maskFile.isFile) ||
                        (request != null && refFiles.any { !it.isFile })
                    ) {
                        MediaStager.deleteStagedFile(item)
                        dao.deleteById(item.id)
                        continue
                    }

                    var lastPct = -1
                    var lastUpdateMs = 0L
                    val progress: (Long, Long) -> Unit = { sent, total ->
                        val pct = if (total > 0) ((sent * 100) / total).toInt().coerceIn(0, 100) else -1
                        val now = SystemClock.elapsedRealtime()
                        if (pct != lastPct && (pct == 100 || lastPct < 0 || (pct - lastPct >= 5 && now - lastUpdateMs >= 400))) {
                            lastPct = pct
                            lastUpdateMs = now
                            updateNotification(
                                params,
                                notifId,
                                buildProgressNotification(
                                    title = item.displayName,
                                    text = "Uploading $place (${Formatters.bytes(sent)} / ${Formatters.bytes(total)})",
                                    percent = pct,
                                    upload = true,
                                    cancelIntent = CancelReceiver.upload(applicationContext, item.id, item.displayName),
                                ),
                            )
                        }
                    }

                    val checkMetered: () -> Unit = {
                        if (!app.unmeteredTracker.mayTransferBulk(cfg, app.prefs.cellularTailscale.value)) {
                            throw IOException("Paused: left unmetered Wi-Fi")
                        }
                    }

                    val taken = if (request != null) {
                        app.api.make(
                            cfg = cfg,
                            key = item.itemKey,
                            request = request,
                            photo = file,
                            filename = item.url.orEmpty(),
                            onProgress = progress,
                            mask = maskFile,
                            refs = refFiles,
                            beforeEachPiece = checkMetered,
                            sourceWorkId = item.sourceWorkId,
                            filmSpotJson = item.filmSpotJson,
                        )
                    } else {
                        val prepared = VideoPreTrimmer.preTrimIfEligible(
                            context = app,
                            sourceFile = file!!,
                            mimeType = item.mimeType,
                            displayName = item.displayName,
                            trimStartMs = item.trimStartMs,
                            trimEndMs = item.trimEndMs,
                        )
                        try {
                            app.api.ingestFile(
                                cfg = cfg,
                                file = prepared.file,
                                filename = item.displayName,
                                mode = item.mode,
                                key = item.itemKey,
                                wish = item.wish,
                                resume = resume && prepared.tempFile == null,
                                onProgress = progress,
                                beforeEachPiece = checkMetered,
                                presetId = item.presetId,
                                trimStartMs = prepared.trimStartMs,
                                trimEndMs = prepared.trimEndMs,
                            )
                        } finally {
                            prepared.cleanup()
                        }
                    }
                    MediaStager.deleteStagedFile(item)
                    dao.deleteById(item.id)
                    val key = taken.key?.takeIf { taken.phone == app.prefs.phoneTag }
                    if (key != null) app.follow(listOf(SentItemEntity(key, item.displayName)))
                }
            } catch (sec: SecurityException) {
                MediaStager.deleteStagedFile(item)
                dao.recordFailure(item.id, sec.message ?: "Blocked non-LAN host")
                return false
            } catch (e: CancellationException) {
                throw e
            } catch (e: ApiClient.PcException) {
                if (e.isPairingRefused) {
                    dao.recordFailure(item.id, "The PC doesn't accept this phone any more. Pair again.")
                    return false
                }
                if (e.isPrivateLocked) {
                    dao.recordRefusal(item.id, "Unlock Private Cubiculum and tap SYNC.")
                } else if (e.isFinal) {
                    dao.recordRefusal(item.id, e.message ?: "Refused by the PC")
                } else if (item.isMake && e.code == 404) {
                    dao.recordRefusal(item.id, "This needs a newer Officina on your PC.")
                } else {
                    dao.recordFailure(item.id, e.message ?: "The PC could not take it")
                    hadTransient = true
                }
            } catch (e: Exception) {
                dao.recordFailure(item.id, e.message ?: "Upload failed")
                hadTransient = true
            } finally {
                TransferCoordinator.release(item.itemKey)
            }
        }

        if (hadTransient) {
            IngestWorker.enqueueWorkManagerOnly(app, kind, byUser = false)
        }
        return false
    }

    private suspend fun runSave(app: UpscalerApp, params: JobParameters, notifId: Int): Boolean {
        val extras = params.extras
        val key = extras.getString(EXTRA_KEY)
        val itemId = extras.getLong(EXTRA_ITEM_ID, -1L)
        if (key == null && itemId < 0L) return false

        val workKey = key ?: SaveWorker.queueKey(itemId)
        val name = extras.getString(EXTRA_NAME).orEmpty().ifBlank { "upscaled" }
        val kind = extras.getString(EXTRA_KIND)
        val includePrivate = extras.getBoolean(EXTRA_PRIVATE, false)

        if (!TransferCoordinator.tryAcquire(workKey)) return false
        try {
            if (!GallerySaver.mayWrite(applicationContext)) {
                SaveWorker.enqueueWorkManagerOnly(applicationContext, key, itemId, name, kind, byUser = true, includePrivate = includePrivate)
                return false
            }

            if (!app.reachPc(wake = true)) throw IOException("Your PC doesn't answer")

            var lastPct = -1
            var lastUpdateMs = 0L
            val saved = GallerySaver.saveWithUri(applicationContext, workKey, name, kind) { to ->
                val onProgress: (Long, Long) -> Unit = { done, total ->
                    val pct = if (total > 0) ((done * 100) / total).toInt().coerceIn(0, 100) else -1
                    val now = SystemClock.elapsedRealtime()
                    if (pct != lastPct && (pct == 100 || lastPct < 0 || (pct - lastPct >= 5 && now - lastUpdateMs >= 400))) {
                        lastPct = pct
                        lastUpdateMs = now
                        updateNotification(
                            params,
                            notifId,
                            buildProgressNotification("Saving to your gallery", name, pct, upload = false),
                        )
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

            val doneIntent = if (includePrivate && saved.uri != null) {
                Intent(Intent.ACTION_VIEW)
                    .setDataAndType(saved.uri, saved.mime)
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            } else if (key != null) {
                PlayerActivity.intent(applicationContext, key, name, kind)
            } else {
                MainActivity.intent(applicationContext, Route.Deck)
            }
            val donePending = PendingIntent.getActivity(
                applicationContext,
                "saved$workKey".hashCode(),
                doneIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            FollowWorker.notify(
                applicationContext,
                workKey,
                NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_DONE)
                    .setSmallIcon(android.R.drawable.stat_sys_download_done)
                    .setContentTitle("Saved to your gallery")
                    .setContentText(name)
                    .setContentIntent(donePending)
                    .setAutoCancel(true)
                    .setOnlyAlertOnce(true)
                    .build(),
            )
            return false
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            app.diag.add("UIDT save failed: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
            if (ApiClient.isLost(e)) {
                SaveWorker.enqueueWorkManagerOnly(applicationContext, key, itemId, name, kind, byUser = false, includePrivate = includePrivate)
            }
            return false
        } finally {
            TransferCoordinator.release(workKey)
        }
    }

    private fun updateNotification(params: JobParameters, notifId: Int, notification: Notification) {
        runCatching {
            setNotification(params, notifId, notification, JOB_END_NOTIFICATION_POLICY_DETACH)
        }
    }

    private fun notifIdFor(params: JobParameters): Int =
        if (params.extras.getString(EXTRA_ACTION) == ACTION_SAVE) {
            UpscalerApp.NOTIF_SAVE_BASE + (params.jobId and 0xFFF)
        } else {
            val kindName = params.extras.getString(EXTRA_KIND)
            IngestWorker.Kind.entries.firstOrNull { it.name == kindName }?.notifId ?: UpscalerApp.NOTIF_SYNC
        }

    private fun buildProgressNotification(
        title: String,
        text: String,
        percent: Int,
        upload: Boolean,
        cancelIntent: PendingIntent? = null,
    ): Notification = NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_SYNC)
        .setSmallIcon(if (upload) android.R.drawable.stat_sys_upload else android.R.drawable.stat_sys_download)
        .setContentTitle(title)
        .setContentText(text)
        .setOngoing(true)
        .setOnlyAlertOnce(true)
        .apply {
            if (percent in 0..100) setProgress(100, percent, false) else setProgress(0, 0, true)
            if (cancelIntent != null) addAction(0, "Cancel", cancelIntent)
        }
        .build()

    companion object {
        private const val EXTRA_ACTION = "action"
        private const val EXTRA_KIND = "kind"
        private const val EXTRA_KEY = "key"
        private const val EXTRA_ITEM_ID = "item_id"
        private const val EXTRA_NAME = "name"
        private const val EXTRA_PRIVATE = "private"

        private const val ACTION_UPLOAD = "upload"
        private const val ACTION_SAVE = "save"

        private const val JOB_ID_UPLOAD_BASE = 8100
        private const val JOB_ID_SAVE_BASE = 8200

        /**
         * Attempts to dispatch a visible user-initiated upload via API 34+ UIDT.
         * Returns `true` if scheduled, `false` to fall back cleanly to WorkManager.
         */
        fun tryScheduleUpload(
            context: Context,
            kind: IngestWorker.Kind,
            estimatedUploadBytes: Long = 16L * 1024 * 1024,
        ): Boolean {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE) return false
            val app = context.applicationContext as? UpscalerApp ?: return false
            if (!app.isVisible || !app.vault.current().isPaired) return false
            val scheduler = context.getSystemService(JobScheduler::class.java) ?: return false
            val extras = PersistableBundle().apply {
                putString(EXTRA_ACTION, ACTION_UPLOAD)
                putString(EXTRA_KIND, kind.name)
            }
            val jobInfo = JobInfo.Builder(
                JOB_ID_UPLOAD_BASE + kind.ordinal,
                ComponentName(context.applicationContext, UidtTransferJobService::class.java),
            )
                .setUserInitiated(true)
                .setEstimatedNetworkBytes(1L * 1024 * 1024, estimatedUploadBytes.coerceAtLeast(1024L))
                // Bare NetworkRequest: intentionally omits NOT_METERED & INTERNET for LAN + Tailscale.
                .setRequiredNetwork(NetworkRequest.Builder().build())
                .setExtras(extras)
                .build()
            return runCatching { scheduler.schedule(jobInfo) == JobScheduler.RESULT_SUCCESS }.getOrDefault(false)
        }

        /**
         * Attempts to dispatch a visible user-initiated save via API 34+ UIDT.
         * Returns `true` if scheduled, `false` to fall back cleanly to WorkManager.
         */
        fun tryScheduleSave(
            context: Context,
            key: String?,
            itemId: Long,
            name: String,
            kind: String?,
            includePrivate: Boolean,
            estimatedDownloadBytes: Long = 32L * 1024 * 1024,
        ): Boolean {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE) return false
            val app = context.applicationContext as? UpscalerApp ?: return false
            if (!app.isVisible || !app.vault.current().isPaired) return false
            val scheduler = context.getSystemService(JobScheduler::class.java) ?: return false
            val workKey = key ?: SaveWorker.queueKey(itemId)
            val extras = PersistableBundle().apply {
                putString(EXTRA_ACTION, ACTION_SAVE)
                if (key != null) putString(EXTRA_KEY, key)
                putLong(EXTRA_ITEM_ID, itemId)
                putString(EXTRA_NAME, name)
                if (kind != null) putString(EXTRA_KIND, kind)
                putBoolean(EXTRA_PRIVATE, includePrivate)
            }
            val jobInfo = JobInfo.Builder(
                JOB_ID_SAVE_BASE + (workKey.hashCode() and 0x3FF),
                ComponentName(context.applicationContext, UidtTransferJobService::class.java),
            )
                .setUserInitiated(true)
                .setEstimatedNetworkBytes(estimatedDownloadBytes.coerceAtLeast(1024L), 64L * 1024)
                .setRequiredNetwork(NetworkRequest.Builder().build())
                .setExtras(extras)
                .build()
            return runCatching { scheduler.schedule(jobInfo) == JobScheduler.RESULT_SUCCESS }.getOrDefault(false)
        }
    }
}
