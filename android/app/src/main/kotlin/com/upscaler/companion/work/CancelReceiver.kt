package com.upscaler.companion.work

import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.database.sqlite.SQLiteException
import androidx.core.app.NotificationCompat
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.MediaStager
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeout

/** The Cancel button of the progress notifications. */
class CancelReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val app = context.applicationContext as UpscalerApp
        val upload = intent.getLongExtra(UPLOAD, -1)
        val key = intent.getStringExtra(KEY)
        val name = intent.getStringExtra(NAME).orEmpty()
        val hold = goAsync()
        scope.launch {
            try {
                // Android gives a button about ten seconds.
                withTimeout(8_000) { if (upload >= 0) stopUpload(app, upload) else if (key != null) stopOnPc(app, key) }
            } catch (e: Exception) {
                app.diag.add("Cancelling failed: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
                FollowWorker.notify(
                    app,
                    key ?: "upload$upload",
                    NotificationCompat.Builder(app, UpscalerApp.CHANNEL_DONE)
                        .setSmallIcon(android.R.drawable.stat_notify_error)
                        .setContentTitle("Not cancelled: $name")
                        .setContentText(if (upload >= 0) "The phone couldn't stop it. Try again." else "Your PC didn't answer. Try again, or stop it there.")
                        .setAutoCancel(true)
                        .build(),
                )
            } finally {
                hold.finish()
            }
        }
    }

    /**
     * Stops the worker that sends it, and takes it off the list. A phone without any space left
     * can't change the list until the worker has let go of the copy it was sending.
     */
    private suspend fun stopUpload(app: UpscalerApp, id: Long) {
        val dao = app.db.dao()
        val item = dao.getAll().firstOrNull { it.id == id } ?: return
        IngestWorker.stopped.update { it + id }
        try {
            MediaStager.deleteStagedFile(item)
            while (true) {
                try {
                    dao.deleteById(id)
                    return
                } catch (_: SQLiteException) {
                    delay(250)
                }
            }
        } finally {
            IngestWorker.stopped.update { it - id }
        }
    }

    private suspend fun stopOnPc(app: UpscalerApp, key: String) {
        app.api.cancelByKey(app.vault.current(), key)
        // Whoever stops it needs no news about it.
        app.db.dao().deleteSent(key)
    }

    companion object {
        private const val KEY = "key"
        private const val UPLOAD = "upload"
        private const val NAME = "name"
        private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

        /** Stops what the PC is doing with the item [key]. */
        fun onPc(context: Context, key: String, name: String): PendingIntent =
            button(context, "cancel$key", Intent().putExtra(KEY, key).putExtra(NAME, name))

        /** Stops sending the item [id] of the list of what waits, and takes it off. */
        fun upload(context: Context, id: Long, name: String): PendingIntent =
            button(context, "cancel-upload$id", Intent().putExtra(UPLOAD, id).putExtra(NAME, name))

        // Each item has its own: a tap never stops another one that got its turn just then.
        private fun button(context: Context, code: String, intent: Intent): PendingIntent = PendingIntent.getBroadcast(
            context, code.hashCode(), intent.setClass(context, CancelReceiver::class.java),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }
}
