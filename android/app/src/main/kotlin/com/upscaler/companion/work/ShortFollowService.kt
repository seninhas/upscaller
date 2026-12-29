package com.upscaler.companion.work

import android.app.Notification
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.ui.MainActivity
import com.upscaler.companion.ui.Route
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/**
 * Standalone Android 14–16 `shortService` (never combined with `dataSync`) for brief live job
 * follow-ups right after a visible user interaction.
 *
 * Strictly enforces a hard 90-second self-stop timer (well below Android's 3-minute `shortService`
 * cap) and implements [onTimeout] to call [stopSelf] immediately if the OS requests early stop.
 */
class ShortFollowService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private var followJob: Job? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val app = applicationContext as UpscalerApp
        val notif = buildNotification("Following active jobs on ${app.vault.current().pcName}…")
        val started = runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                startForeground(UpscalerApp.NOTIF_SHORT_FOLLOW, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SHORT_SERVICE)
            } else {
                startForeground(UpscalerApp.NOTIF_SHORT_FOLLOW, notif)
            }
        }.isSuccess
        if (!started) {
            stopSelf(startId)
            return START_NOT_STICKY
        }

        if (followJob?.isActive != true) {
            followJob = scope.launch {
                try {
                    withTimeoutOrNull(MAX_RUN_MS) {
                        while (true) {
                            if (app.foregroundDeckActive.get()) break
                            val done = FollowWorker.checkOnceNow(app)
                            if (done || app.db.dao().sent().isEmpty()) break
                            delay(POLL_INTERVAL_MS)
                        }
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (_: Exception) {
                    // Hand off quietly to FollowWorker on transient failures.
                } finally {
                    if (app.vault.current().isPaired && app.db.dao().sent().isNotEmpty()) {
                        FollowWorker.enqueue(app, later = true)
                    }
                    stopSelf()
                }
            }
        }
        return START_NOT_STICKY
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        followJob?.cancel()
        stopSelf()
    }

    override fun onDestroy() {
        followJob?.cancel()
        scope.cancel()
        super.onDestroy()
    }

    private fun buildNotification(text: String): Notification {
        val open = PendingIntent.getActivity(
            applicationContext,
            "short_follow".hashCode(),
            MainActivity.intent(applicationContext, Route.Deck),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        return NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_FOLLOW)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle("Nuntius")
            .setContentText(text)
            .setContentIntent(open)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .build()
    }

    companion object {
        const val MAX_RUN_MS: Long = 90_000L
        private const val POLL_INTERVAL_MS: Long = 4_000L

        /** Starts [ShortFollowService] strictly while visible, wrapped in try/catch. */
        fun startIfVisible(app: UpscalerApp) {
            if (!app.isVisible || !app.vault.current().isPaired) return
            runCatching {
                ContextCompat.startForegroundService(app, Intent(app, ShortFollowService::class.java))
            }
        }
    }
}
