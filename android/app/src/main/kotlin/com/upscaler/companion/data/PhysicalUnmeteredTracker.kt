package com.upscaler.companion.data

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.util.concurrent.ConcurrentHashMap

/**
 * Tracks whether the phone has a physical unmetered Wi-Fi or Ethernet link underneath any active
 * VPN (such as Tailscale).
 *
 * On Android, an active VPN transport can cause WorkManager's `NetworkType.UNMETERED` constraint to
 * stall indefinitely even while connected to home Wi-Fi. Tracking physical `NOT_VPN + NOT_METERED`
 * transports directly lets Nuntius schedule `NetworkType.CONNECTED` safely when physical unmetered
 * Wi-Fi is up and re-verify before every 64 MiB upload chunk.
 */
class PhysicalUnmeteredTracker(
    context: Context,
    private val onPhysicalUnmeteredAvailable: () -> Unit = {},
    private val onTopologyChanged: () -> Unit = {},
) {
    private val cm = context.applicationContext.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
    private val activeNetworks = ConcurrentHashMap.newKeySet<Network>()

    private val _hasPhysicalUnmeteredWifi = MutableStateFlow(false)
    val hasPhysicalUnmeteredWifi: StateFlow<Boolean> = _hasPhysicalUnmeteredWifi.asStateFlow()

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            val wasEmpty = activeNetworks.isEmpty()
            activeNetworks.add(network)
            _hasPhysicalUnmeteredWifi.value = activeNetworks.isNotEmpty()
            onTopologyChanged()
            if (wasEmpty) onPhysicalUnmeteredAvailable()
        }

        override fun onCapabilitiesChanged(network: Network, networkCapabilities: NetworkCapabilities) {
            val ok = isPhysicalUnmetered(networkCapabilities)
            if (ok) activeNetworks.add(network) else activeNetworks.remove(network)
            _hasPhysicalUnmeteredWifi.value = activeNetworks.isNotEmpty()
        }

        override fun onLost(network: Network) {
            activeNetworks.remove(network)
            _hasPhysicalUnmeteredWifi.value = activeNetworks.isNotEmpty()
            onTopologyChanged()
        }

        override fun onUnavailable() {
            activeNetworks.clear()
            _hasPhysicalUnmeteredWifi.value = false
        }
    }

    fun start() {
        val manager = cm ?: return
        // Seed initial state synchronously if active network already matches.
        runCatching {
            val caps = manager.getNetworkCapabilities(manager.activeNetwork)
            if (caps != null && isPhysicalUnmetered(caps)) {
                _hasPhysicalUnmeteredWifi.value = true
            }
        }
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
            .build()
        runCatching { manager.registerNetworkCallback(request, callback) }
    }

    fun isVpnActive(): Boolean {
        val manager = cm ?: return false
        return runCatching {
            manager.getNetworkCapabilities(manager.activeNetwork)
                ?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true
        }.getOrDefault(false)
    }

    /**
     * Returns true when transfers are allowed under metering rules:
     * - physical unmetered Wi-Fi/Ethernet is active, OR
     * - the user explicitly opted into Tailscale over cellular and has a Tailscale host configured.
     */
    fun mayTransferBulk(cfg: ServerConfig, cellularTailscaleOptIn: Boolean): Boolean {
        if (hasPhysicalUnmeteredWifi.value) return true
        return cellularTailscaleOptIn && !cfg.tailscaleHost.isNullOrBlank()
    }

    companion object {
        private fun isPhysicalUnmetered(caps: NetworkCapabilities): Boolean {
            val physical = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
                caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
            return physical &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN) &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
        }
    }
}
