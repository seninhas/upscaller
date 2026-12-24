package com.upscaler.companion.work

import android.content.Context
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.PhoneReport
import java.io.File
import java.io.IOException
import java.util.concurrent.TimeUnit

/** Sends a phone check that could not reach the PC when it was made. */
class ReportWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val app = applicationContext as UpscalerApp
        val file = file(app)
        if (!file.isFile || !app.vault.current().isPaired) return Result.success()
        if (!app.api.ping(app.vault.current()) && !app.finder.find()) return Result.retry()
        val cfg = app.vault.current()
        return try {
            app.api.sendReport(cfg, file.readText())
            file.delete()
            Result.success()
        } catch (e: ApiClient.PcTooOldException) {
            Result.failure()
        } catch (e: IOException) {
            Result.retry()
        }
    }

    companion object {
        private const val WORK = "upscaler_phone_report"
        private fun file(context: Context) = File(context.filesDir, "phone_report.json")

        fun sendLater(context: Context, report: PhoneReport) {
            file(context).writeText(report.toJson())
            // Any network, unlike links: a metered Wi-Fi may be the very thing to report.
            val request = OneTimeWorkRequestBuilder<ReportWorker>()
                .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
                .setBackoffCriteria(BackoffPolicy.LINEAR, 30, TimeUnit.SECONDS)
                .build()
            WorkManager.getInstance(context).enqueueUniqueWork(WORK, ExistingWorkPolicy.REPLACE, request)
        }

        /** Drops an older report still waiting, once a newer one got through. */
        fun forget(context: Context) {
            WorkManager.getInstance(context).cancelUniqueWork(WORK)
            file(context).delete()
        }
    }
}
