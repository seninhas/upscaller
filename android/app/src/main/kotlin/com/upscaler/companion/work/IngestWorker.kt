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
import androidx.work.WorkInfo
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PcQueueItem
import com.upscaler.companion.data.PendingIngestDao
import com.upscaler.companion.data.PendingIngestEntity
import com.upscaler.companion.data.SentItemEntity
import com.upscaler.companion.data.VideoPreTrimmer
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.io.IOException
import java.util.concurrent.TimeUnit

/**
 * Drains the dual offline queue (queued URL links + staged local images/videos) over Wi-Fi LAN
 * once the paired Windows Upscaler PC (or its low-energy background daemon) is reachable.
 *
 * Links, files and pictures to make are separate jobs, so sending a link never waits for, or
 * restarts, a long video upload.
 *
 * Uses WorkManager with [NetworkType.UNMETERED] (Wi-Fi) and growing pauses between tries so items
 * queued while away from home automatically flush when the phone reconnects to home Wi-Fi.
 */
class IngestWorker(
    appContext: Context,
    params: WorkerParameters,
) : CoroutineWorker(appContext, params) {

    enum class Kind(val entityKind: String, val workName: String, val notifId: Int) {
        LINKS(PendingIngestEntity.KIND_LINK, "upscaler_wifi_link_sync", UpscalerApp.NOTIF_SYNC_DONE),
        FILES(PendingIngestEntity.KIND_MEDIA, "upscaler_wifi_ingest_sync", UpscalerApp.NOTIF_SYNC),
        MAKE(PendingIngestEntity.KIND_MAKE, "upscaler_wifi_make_sync", UpscalerApp.NOTIF_SYNC_MAKE),
    }

    /** Files, for a job queued by a version of the app that had one job for everything. */
    private val kind = Kind.entries.firstOrNull { it.name == inputData.getString(KEY_KIND) } ?: Kind.FILES

    override suspend fun doWork(): Result {
        val app = applicationContext as UpscalerApp
        val dao = app.db.dao()
        if (kind == Kind.FILES || kind == Kind.MAKE) sweepOrphanedStaged(app, dao)

        val pending = dao.getPendingByKind(kind.entityKind)
        if (pending.isEmpty()) return Result.success()

        if (!app.vault.current().isPaired) return Result.success()

        // Fast LAN reachability check before attempting uploads; retry quietly if PC is asleep/away.
        // It may also just have a new address.
        // A PC that sleeps is woken only for something the user just did, not again and again.
        val wake = inputData.getBoolean(KEY_BY_USER, false) && runAttemptCount == 0
        if (!app.reachPc(wake) { setForegroundSafely(buildNotification("Waking ${app.vault.current().pcName}…", -1)) }) {
            app.diag.add("${pending.size} ${kind.name.lowercase()} waiting: no answer from the PC, attempt ${runAttemptCount + 1}")
            return Result.retry()
        }
        val cfg = app.vault.current()

        // The PC may have got a newer version since, or an older one.
        if (kind == Kind.FILES) runCatching { app.health(cfg) }
        val resume = AppPrefs.RESUME in app.prefs.features.value

        setForegroundSafely(buildNotification("Syncing ${pending.size} item(s) to ${cfg.pcName}…", -1))

        var hadTransientFailure = false
        for ((index, item) in pending.withIndex()) {
            if (isStopped) return Result.retry()
            if (!TransferCoordinator.tryAcquire(item.itemKey)) continue
            val place = "${index + 1} of ${pending.size}"
            try {
                if (item.isLink) {
                    val url = item.url ?: continue
                    setForegroundSafely(buildNotification("Sending link $place", -1))
                    // Not cancellable halfway: a link the PC has but the queue still holds
                    // would be sent again.
                    withContext(NonCancellable) {
                        val taken = app.api.ingestLink(cfg, url, item.mode, item.itemKey, item.wish, presetId = item.presetId)
                        dao.deleteById(item.id)
                        follow(app, taken, item)
                    }
                    app.linkSent.tryEmit(Unit)
                    app.diag.add("Link accepted by the PC")
                } else {
                    val path = item.stagedPath
                    val file = if (path != null) File(path) else null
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
                    val progress = { sent: Long, total: Long ->
                        val pct = if (total > 0) ((sent * 100) / total).toInt().coerceIn(0, 100) else -1
                        if (pct != lastPct && (pct % 5 == 0 || pct == 100)) {
                            lastPct = pct
                            setForegroundSafelyBlocking(
                                buildNotification(
                                    "Uploading $place (${Formatters.bytes(sent)} / ${Formatters.bytes(total)})",
                                    pct,
                                    item,
                                )
                            )
                        }
                    }
                    val checkMetered: () -> Unit = {
                        if (!app.unmeteredTracker.mayTransferBulk(cfg, app.prefs.cellularTailscale.value)) {
                            throw IOException("Paused: left unmetered Wi-Fi")
                        }
                    }
                    val taken = unlessRemoved(dao, item.id) {
                        if (request != null) {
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
                    }
                    if (taken == null) {
                        // The copy first: a full phone has no room to change the list until it is gone.
                        MediaStager.deleteStagedFile(item)
                        dao.deleteById(item.id)
                        try {
                            app.api.dropUpload(cfg, item.itemKey)
                        } catch (e: IOException) {
                            app.diag.add("The PC doesn't know yet that an upload was cancelled: ${e.message.orEmpty()}")
                        }
                        continue
                    }
                    MediaStager.deleteStagedFile(item)
                    dao.deleteById(item.id)
                    follow(app, taken, item)
                }
            } catch (sec: SecurityException) {
                MediaStager.deleteStagedFile(item)
                dao.recordFailure(item.id, sec.message ?: "Blocked non-LAN host")
                return Result.failure()
            } catch (e: CancellationException) {
                throw e
            } catch (e: ApiClient.PcException) {
                app.diag.add("The PC answered ${e.code}: ${e.message.orEmpty()}")
                if (e.isPairingRefused) {
                    // Every item would get the same answer until the phone is paired again.
                    dao.recordFailure(item.id, "The PC doesn't accept this phone any more. Pair again.")
                    return Result.failure()
                }
                if (e.isPrivateLocked) {
                    dao.recordRefusal(item.id, "Unlock Private Cubiculum and tap SYNC.")
                } else if (e.isFinal) {
                    dao.recordRefusal(item.id, e.message ?: "Refused by the PC")
                } else if (item.isMake && e.code == 404) {
                    dao.recordRefusal(item.id, "This needs a newer Officina on your PC.")
                } else {
                    dao.recordFailure(item.id, e.message ?: "The PC could not take it")
                    hadTransientFailure = true
                }
            } catch (e: Exception) {
                dao.recordFailure(item.id, e.message ?: "Upload failed")
                app.diag.add("Sending failed: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
                hadTransientFailure = true
                // If PC dropped off the network mid-sync, stop and let WorkManager retry on Wi-Fi.
                if (!app.api.ping(cfg)) {
                    return Result.retry()
                }
            } finally {
                TransferCoordinator.release(item.itemKey)
            }
        }

        return if (hadTransientFailure) Result.retry() else Result.success()
    }

    /** Deletes orphaned files left in `filesDir/staged/` after crashes without touching active staging. */
    private suspend fun sweepOrphanedStaged(app: UpscalerApp, dao: PendingIngestDao) {
        runCatching {
            val stagedDir = File(app.filesDir, "staged")
            val files = stagedDir.listFiles() ?: return
            val referenced = buildSet {
                for (row in dao.getAll()) {
                    row.stagedPath?.let(::add)
                    row.maskPath?.let(::add)
                    addAll(row.refPaths())
                }
            }
            val cutoff = System.currentTimeMillis() - TimeUnit.MINUTES.toMillis(5)
            for (file in files) {
                if (file.isFile && file.absolutePath !in referenced && file.lastModified() < cutoff) {
                    file.delete()
                }
            }
        }
    }

    /** What [send] returns, or null if the item was taken off the list meanwhile: then it stops at once. */
    private suspend fun <T : Any> unlessRemoved(dao: PendingIngestDao, id: Long, send: suspend () -> T): T? = coroutineScope {
        val sending = async { send() }
        val watching = launch {
            combine(dao.observeAll(), stopped) { all, stopped -> id in stopped || all.none { it.id == id } }.first { it }
            sending.cancel()
        }
        try {
            sending.await()
        } catch (e: CancellationException) {
            // Not if the whole job was stopped.
            ensureActive()
            null
        } finally {
            watching.cancel()
        }
    }

    /** An older PC says nothing about whose item it is; then there is nothing to follow it by. */
    private suspend fun follow(app: UpscalerApp, taken: PcQueueItem, item: PendingIngestEntity) {
        val key = taken.key?.takeIf { taken.phone == app.prefs.phoneTag } ?: return
        app.follow(listOf(SentItemEntity(key, item.displayName)))
    }

    private suspend fun setForegroundSafely(notification: Notification) {
        runCatching { setForeground(foregroundInfo(notification)) }
    }

    private fun setForegroundSafelyBlocking(notification: Notification) {
        runCatching { setForegroundAsync(foregroundInfo(notification)) }
    }

    private fun foregroundInfo(notification: Notification): ForegroundInfo =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ForegroundInfo(kind.notifId, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            ForegroundInfo(kind.notifId, notification)
        }

    /** With the [item] being uploaded, it can be stopped from here. */
    private fun buildNotification(text: String, percent: Int, item: PendingIngestEntity? = null): Notification =
        NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_SYNC)
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle(item?.displayName ?: "Nuntius")
            .setContentText(text)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .apply {
                if (percent in 0..100) setProgress(100, percent, false)
                else setProgress(0, 0, true)
                if (item != null) addAction(0, "Cancel", CancelReceiver.upload(applicationContext, item.id, item.displayName))
            }
            .build()

    companion object {
        private const val KEY_KIND = "kind"
        private const val KEY_BY_USER = "by_user"

        /** Uploads the user cancelled, until they are off the list. */
        val stopped = MutableStateFlow(emptySet<Long>())

        private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

        /**
         * Starts sending what waits, both links and files unless [kinds] says otherwise. If the
         * user asked for it just now ([byUser]) while visible on API 34+, dispatches a UIDT job
         * first with clean WorkManager fallback.
         */
        fun enqueue(context: Context, vararg kinds: Kind = Kind.entries.toTypedArray(), byUser: Boolean = false) {
            val app = context.applicationContext as? UpscalerApp
            val remaining = if (byUser && Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && app?.isVisible == true) {
                kinds.filterNot { kind -> UidtTransferJobService.tryScheduleUpload(context, kind) }
            } else {
                kinds.toList()
            }
            if (remaining.isEmpty()) return
            enqueueWorkManagerOnly(context, *remaining.toTypedArray(), byUser = byUser)
        }

        internal fun enqueueWorkManagerOnly(context: Context, vararg kinds: Kind, byUser: Boolean = false) {
            val app = context.applicationContext as? UpscalerApp
            val wm = WorkManager.getInstance(context.applicationContext)
            val networkType = preferredNetworkType(app)
            scope.launch {
                for (kind in kinds) {
                    // A running job is left to finish, then followed by this one. One waiting to
                    // retry is replaced, so that it starts now.
                    val running = wm.getWorkInfosForUniqueWorkFlow(kind.workName).first()
                        .any { it.state == WorkInfo.State.RUNNING }
                    val policy = if (running) ExistingWorkPolicy.APPEND_OR_REPLACE else ExistingWorkPolicy.REPLACE
                    wm.enqueueUniqueWork(kind.workName, policy, request(kind, byUser, networkType))
                }
            }
        }

        /**
         * VPN-aware metering: when physical unmetered Wi-Fi is active alongside a VPN (e.g.
         * Tailscale), Android's `NetworkType.UNMETERED` can stall — schedule `CONNECTED` and
         * re-check [PhysicalUnmeteredTracker] before every 64 MiB chunk instead.
         */
        internal fun preferredNetworkType(app: UpscalerApp?): NetworkType {
            if (app == null) return NetworkType.UNMETERED
            val cfg = app.vault.current()
            val vpnOnWifi = app.unmeteredTracker.hasPhysicalUnmeteredWifi.value && app.unmeteredTracker.isVpnActive()
            val cellularTailscale = app.prefs.cellularTailscale.value && !cfg.tailscaleHost.isNullOrBlank()
            return if (vpnOnWifi || cellularTailscale) NetworkType.CONNECTED else NetworkType.UNMETERED
        }

        private fun request(kind: Kind, byUser: Boolean, networkType: NetworkType) = OneTimeWorkRequestBuilder<IngestWorker>()
            .setInputData(workDataOf(KEY_KIND to kind.name, KEY_BY_USER to byUser))
            .setConstraints(Constraints.Builder().setRequiredNetworkType(networkType).build())
            // Linear: doubling would soon mean hours between tries, long after the PC is back.
            .setBackoffCriteria(BackoffPolicy.LINEAR, 15, TimeUnit.SECONDS)
            .build()
    }
}
