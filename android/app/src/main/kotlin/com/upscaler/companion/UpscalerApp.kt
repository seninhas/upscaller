package com.upscaler.companion

import android.app.Application
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.LanDiscovery
import com.upscaler.companion.data.PendingIngestDb
import com.upscaler.companion.data.TokenVault
import com.upscaler.companion.work.IngestWorker
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch

class UpscalerApp : Application() {
    lateinit var vault: TokenVault
        private set
    lateinit var db: PendingIngestDb
        private set
    lateinit var api: ApiClient
        private set
    lateinit var discovery: LanDiscovery
        private set

    private val appScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    override fun onCreate() {
        super.onCreate()
        vault = TokenVault(this)
        db = PendingIngestDb.get(this)
        api = ApiClient()
        discovery = LanDiscovery(this)
        createNotificationChannels()
        registerWifiSyncTrigger()
    }

    private fun createNotificationChannels() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        nm.createNotificationChannel(
            NotificationChannel(
                CHANNEL_SYNC,
                "PC Sync & Uploads",
                NotificationManager.IMPORTANCE_LOW
            ).apply {
                description = "Shows upload and download progress with your Upscaler PC over Wi-Fi."
            }
        )
    }

    /**
     * Automatically triggers WorkManager sync of the dual offline queue (URLs + staged media)
     * whenever the phone joins a Wi-Fi network.
     */
    private fun registerWifiSyncTrigger() {
        val cm = getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        val req = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .build()
        runCatching {
            cm.registerNetworkCallback(req, object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) {
                    appScope.launch {
                        if (vault.current().isPaired && db.dao().count() > 0) {
                            IngestWorker.enqueue(this@UpscalerApp)
                        }
                    }
                }
            })
        }
    }

    companion object {
        const val CHANNEL_SYNC = "upscaler_sync"
    }
}
