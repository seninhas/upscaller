package com.upscaler.companion.work

import android.app.Notification
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import com.upscaler.companion.UpscalerApp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/**
 * Brief `shortService` started when a UnifiedPush wakeup arrives so Nuntius can check finished PC
 * jobs reliably and post completion notifications before stopping immediately.
 */
class RaiseToForegroundService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val app = applicationContext as UpscalerApp
        val notif = buildNotification()
        val ok = runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                startForeground(UpscalerApp.NOTIF_PUSH_WAKE, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SHORT_SERVICE)
            } else {
                startForeground(UpscalerApp.NOTIF_PUSH_WAKE, notif)
            }
        }.isSuccess
        if (!ok) {
            stopSelf(startId)
            return START_NOT_STICKY
        }

        scope.launch {
            try {
                withTimeoutOrNull(MAX_WAKE_MS) {
                    FollowWorker.checkOnceNow(app)
                }
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                // Best effort; periodic FollowWorker remains as safety net.
            } finally {
                stopSelf(startId)
            }
        }
        return START_NOT_STICKY
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        stopSelf()
    }

    override fun onDestroy() {
        scope.cancel()
        super.onDestroy()
    }

    private fun buildNotification(): Notification =
        NotificationCompat.Builder(applicationContext, UpscalerApp.CHANNEL_FOLLOW)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle("Nuntius")
            .setContentText("Checking finished Officina jobs…")
            .setSilent(true)
            .setOngoing(true)
            .build()

    companion object {
        private const val MAX_WAKE_MS: Long = 15_000L

        fun trigger(app: UpscalerApp) {
            runCatching {
                ContextCompat.startForegroundService(app, Intent(app, RaiseToForegroundService::class.java))
            }
        }
    }
}
