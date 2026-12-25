package com.upscaler.companion.data

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Handler
import android.os.Looper
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import java.util.concurrent.CopyOnWriteArraySet

data class DiscoveredPc(
    val name: String,
    val host: String,
    val port: Int,
)

/**
 * Discovers Upscaler PC instances advertising `_upscaler._tcp.` on the local Wi-Fi LAN.
 * Automatically heals DHCP IP changes for a paired PC when the phone rejoins home Wi-Fi.
 * Reference-counted so MainActivity and PcFinder can share one NSD discovery session safely.
 */
class LanDiscovery(context: Context) {
    private val nsd = context.applicationContext.getSystemService(Context.NSD_SERVICE) as? NsdManager
    private val _found = MutableStateFlow<List<DiscoveredPc>>(emptyList())
    val found: StateFlow<List<DiscoveredPc>> = _found.asStateFlow()
    private val main = Handler(Looper.getMainLooper())
    private val subscribers = CopyOnWriteArraySet<(DiscoveredPc) -> Unit>()
    private val lock = Any()

    @Volatile
    private var listener: NsdManager.DiscoveryListener? = null

    /** Subscribes to LAN discovery and returns a handle that stops it when the last subscriber closes. */
    fun acquire(onResolved: (DiscoveredPc) -> Unit = {}): AutoCloseable {
        val cb: (DiscoveredPc) -> Unit = { pc -> onResolved(pc) }
        synchronized(lock) {
            subscribers.add(cb)
            if (listener == null) startLocked()
        }
        return AutoCloseable {
            synchronized(lock) {
                subscribers.remove(cb)
                if (subscribers.isEmpty()) stopLocked()
            }
        }
    }

    private fun startLocked() {
        val mgr = nsd ?: return
        val dl = object : NsdManager.DiscoveryListener {
            private val self = this

            override fun onDiscoveryStarted(serviceType: String) {}
            override fun onDiscoveryStopped(serviceType: String) {}
            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                synchronized(lock) { if (listener === self) stopLocked() }
            }

            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {
                synchronized(lock) { if (listener === self) stopLocked() }
            }

            override fun onServiceFound(service: NsdServiceInfo) {
                if (service.serviceType.contains("_upscaler._tcp")) resolve(service)
            }

            private fun resolve(service: NsdServiceInfo) {
                @Suppress("DEPRECATION")
                mgr.resolveService(service, object : NsdManager.ResolveListener {
                    override fun onResolveFailed(info: NsdServiceInfo, errorCode: Int) {
                        // Older Android looks up one PC at a time: wait for the turn.
                        if (errorCode == NsdManager.FAILURE_ALREADY_ACTIVE) {
                            main.postDelayed({ if (listener === self) resolve(service) }, 300)
                        }
                    }

                    override fun onServiceResolved(info: NsdServiceInfo) {
                        @Suppress("DEPRECATION")
                        val host = info.host?.hostAddress ?: return
                        if (!LanGuard.isPrivateLanHost(host)) return
                        val pc = DiscoveredPc(name = info.serviceName, host = host, port = info.port)
                        _found.update { list -> list.filterNot { it.name == pc.name && it.port == pc.port } + pc }
                        for (sub in subscribers) sub(pc)
                    }
                })
            }

            override fun onServiceLost(service: NsdServiceInfo) {
                _found.update { list -> list.filterNot { it.name == service.serviceName } }
            }
        }
        listener = dl
        // Nobody said which ones went while it wasn't looking.
        _found.value = emptyList()
        runCatching { mgr.discoverServices(SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, dl) }
    }

    private fun stopLocked() {
        val mgr = nsd ?: return
        val dl = listener ?: return
        listener = null
        runCatching { mgr.stopServiceDiscovery(dl) }
    }

    companion object {
        const val SERVICE_TYPE = "_upscaler._tcp."
    }
}
