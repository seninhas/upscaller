package com.upscaler.companion.work

import android.app.Notification
import android.content.Context
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.SystemClock
import androidx.core.app.NotificationCompat
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.BackedUpEntity
import com.upscaler.companion.data.BackupNote
import com.upscaler.companion.data.PhoneGallery
import com.upscaler.companion.data.Shot
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.io.IOException
import java.io.InputStream
import java.security.MessageDigest
import java.util.concurrent.TimeUnit

/**
 * Copies new pictures and videos to the PC, only over Wi-Fi. It never changes or deletes anything
 * on the phone. Android gives it about ten minutes at a time; it goes on where it stopped.
 */
class BackupWorker(appContext: Context, params: WorkerParameters) : CoroutineWorker(appContext, params) {
    private val app = applicationContext as UpscalerApp

    override suspend fun doWork(): Result {
        if (!wanted(app)) {
            schedule(app)
            return Result.success()
        }
        TransferCoordinator.withLock(WORK) { round() }
        return Result.success()
    }

    private suspend fun round() {
        val dao = app.db.dao()
        if (PhoneGallery.access(app) == PhoneGallery.Access.NONE) {
            app.prefs.setBackupNote(app.prefs.backupNote.value.copy(problem = "This app may no longer see your photos. Turn the backup off and on to allow it."))
            return
        }

        val all = PhoneGallery.list(app)
        val known = dao.backedUp().associate { it.mediaKey to (it.refusal != null) }
        val waiting = Shot.toSend(all, known.keys, app.prefs.backupSince.value)
        // What was deleted on the phone doesn't count any more; on the PC it stays.
        val here = all.mapNotNull { known[it.key] }
        var note = BackupNote(done = here.count { !it }, left = waiting.size, refused = here.count { it }, finishedMs = app.prefs.backupNote.value.finishedMs)
        app.prefs.setBackupNote(note)

        // Behind a VPN it takes Android a moment to say what is below it.
        withTimeoutOrNull(3_000) { app.unmeteredTracker.hasPhysicalUnmeteredWifi.first { it } } ?: return
        if (!app.reachPc(wake = false)) return

        var failed = 0
        var lastFailure: String? = null
        for (shot in waiting) {
            currentCoroutineContext().ensureActive()
            if (!wanted(app)) return
            show(shot.name, note.left)
            try {
                send(shot)
                dao.insertBackedUp(BackedUpEntity(shot.key))
                note = note.copy(done = note.done + 1, left = note.left - 1)
                app.prefs.setBackupNote(note)
            } catch (e: CancellationException) {
                throw e
            } catch (e: ApiClient.PcException) {
                app.diag.add("Backup: the PC answered ${e.code}: ${e.message.orEmpty()}")
                when {
                    e.isPairingRefused -> return stop(note, "The PC doesn't accept this phone any more. Pair again.")
                    e.code == FULL -> return stop(note, e.message)
                    e.isFinal -> {
                        dao.insertBackedUp(BackedUpEntity(shot.key, refusal = e.message ?: "Refused by the PC"))
                        note = note.copy(left = note.left - 1, refused = note.refused + 1)
                        app.prefs.setBackupNote(note)
                    }
                    else -> {
                        failed++
                        lastFailure = e.message
                    }
                }
            } catch (_: LeftWifi) {
                return
            } catch (e: Exception) {
                // The PC is gone, or just this file can't be read.
                app.diag.add("Backup: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
                if (!app.api.ping(app.vault.current())) return
                failed++
                lastFailure = "Some files couldn't be read or sent. They will be tried again."
            }
            if (failed >= TOO_MANY) return stop(note, lastFailure)
        }
        app.prefs.setBackupNote(note.copy(finishedMs = System.currentTimeMillis(), problem = lastFailure))
    }

    private fun stop(note: BackupNote, why: String?) = app.prefs.setBackupNote(note.copy(problem = why))

    private suspend fun send(shot: Shot) = withContext(Dispatchers.IO) {
        val (sum, size) = PhoneGallery.open(app, shot).use { sumOf(it) }
        if (size == 0L) throw IOException("${shot.name} is empty")
        var shown = SystemClock.elapsedRealtime()
        app.api.backUp(
            cfg = app.vault.current(),
            sum = sum,
            size = size,
            name = shot.name,
            month = shot.month(),
            takenMs = shot.atMs,
            open = { PhoneGallery.open(app, shot) },
            beforeEachPiece = { if (!app.unmeteredTracker.hasPhysicalUnmeteredWifi.value) throw LeftWifi() },
            onProgress = { sent, total ->
                val now = SystemClock.elapsedRealtime()
                if (now - shown >= 1_000) {
                    shown = now
                    show(shot.name, app.prefs.backupNote.value.left, ((sent * 100) / total).toInt())
                }
            },
        )
    }

    /** Mobile data is never used, whatever else is allowed to. */
    private class LeftWifi : IOException("Paused: left Wi-Fi")

    /** In the background Android may refuse to show it; then the time it gives is all there is. */
    private fun show(name: String, left: Int, percent: Int = -1) {
        val n: Notification = NotificationCompat.Builder(app, UpscalerApp.CHANNEL_SYNC)
            .setSmallIcon(android.R.drawable.stat_sys_upload)
            .setContentTitle(if (left == 1) "Backing up the last file" else "Backing up, $left left")
            .setContentText(name)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setProgress(100, percent.coerceAtLeast(0), percent < 0)
            .build()
        val info = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            ForegroundInfo(UpscalerApp.NOTIF_BACKUP, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            ForegroundInfo(UpscalerApp.NOTIF_BACKUP, n)
        }
        runCatching { setForegroundAsync(info) }
    }

    companion object {
        private const val WORK = "nuntius_backup"
        private const val PERIODIC_WORK = "nuntius_backup_periodic"

        /** The PC has too little space left. */
        private const val FULL = 507

        /** After so many failures in a round something else is wrong than the files. */
        private const val TOO_MANY = 5

        fun wanted(app: UpscalerApp): Boolean =
            app.vault.current().isPaired && AppPrefs.BACKUP in app.prefs.features.value && app.prefs.backup.value

        private fun constraints(app: UpscalerApp): Constraints {
            // A VPN hides from Android's own check that there is Wi-Fi below it.
            val behindVpn = app.unmeteredTracker.hasPhysicalUnmeteredWifi.value && app.unmeteredTracker.isVpnActive()
            return Constraints.Builder()
                .setRequiredNetworkType(if (behindVpn) NetworkType.CONNECTED else NetworkType.UNMETERED)
                .setRequiresCharging(app.prefs.backupCharging.value)
                .build()
        }

        /** Looks for new pictures now. */
        fun enqueue(app: UpscalerApp) {
            if (!wanted(app)) return
            val request = OneTimeWorkRequestBuilder<BackupWorker>().setConstraints(constraints(app)).build()
            WorkManager.getInstance(app).enqueueUniqueWork(WORK, ExistingWorkPolicy.REPLACE, request)
        }

        /** Turns looking every 15 minutes, the shortest Android has, on or off as it should be. */
        fun schedule(app: UpscalerApp) {
            val work = WorkManager.getInstance(app)
            if (!wanted(app)) {
                // Not for want of an answer from the PC, which may just be off.
                if (!app.prefs.backup.value) work.cancelUniqueWork(WORK)
                work.cancelUniqueWork(PERIODIC_WORK)
                return
            }
            val request = PeriodicWorkRequestBuilder<BackupWorker>(15, TimeUnit.MINUTES).setConstraints(constraints(app)).build()
            work.enqueueUniquePeriodicWork(PERIODIC_WORK, ExistingPeriodicWorkPolicy.UPDATE, request)
        }

        /** The SHA-256 of all of [from], and how many bytes that were. */
        internal suspend fun sumOf(from: InputStream): Pair<String, Long> {
            val digest = MessageDigest.getInstance("SHA-256")
            val buf = ByteArray(256 * 1024)
            var size = 0L
            while (true) {
                currentCoroutineContext().ensureActive()
                val n = from.read(buf)
                if (n < 0) break
                digest.update(buf, 0, n)
                size += n
            }
            return digest.digest().joinToString("") { "%02x".format(it) } to size
        }
    }
}
