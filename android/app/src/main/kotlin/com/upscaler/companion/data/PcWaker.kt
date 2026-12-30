package com.upscaler.companion.data

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress

/** Wakes the PC from sleep with a dual-port (UDP :9 and UDP :7) "magic packet". */
class PcWaker(private val api: ApiClient, private val diag: DiagLog) {

    /** Sends the signal until the PC answers, for up to [timeoutMs]. */
    suspend fun wake(cfg: ServerConfig, target: WakeTarget, timeoutMs: Long = 45_000): Boolean {
        val packet = target.mac?.let(::magicPacket) ?: return false
        diag.add("Waking the PC (UDP :9 & :7)")
        val start = System.nanoTime()
        fun elapsedMs() = (System.nanoTime() - start) / 1_000_000
        val destinations = buildList {
            if (!target.broadcast.isNullOrBlank()) add(target.broadcast.trim())
            add("255.255.255.255")
            if (cfg.lanHost.isNotBlank()) add(cfg.lanHost.trim())
        }
        while (elapsedMs() < timeoutMs) {
            send(packet, destinations)
            if (api.ping(cfg)) {
                diag.add("The PC answered after ${elapsedMs() / 1000} s")
                return true
            }
            delay(1_500)
        }
        diag.add("The PC didn't wake up")
        return false
    }

    private suspend fun send(packet: ByteArray, hosts: List<String>) = withContext(Dispatchers.IO) {
        runCatching {
            DatagramSocket().use { socket ->
                socket.broadcast = true
                for (host in hosts.distinct().filter { it == "255.255.255.255" || LanGuard.isPrivateLanHost(it) }) {
                    val addr = runCatching { InetAddress.getByName(host) }.getOrNull() ?: continue
                    for (port in WOL_PORTS) {
                        // One address or port may be filtered: try both standard WoL ports (:9 and :7).
                        runCatching { socket.send(DatagramPacket(packet, packet.size, addr, port)) }
                    }
                }
            }
        }
    }

    companion object {
        /** Standard Wake-on-LAN UDP ports: Discard (:9) and Echo (:7) for S0ix/NIC compatibility. */
        val WOL_PORTS: IntArray = intArrayOf(9, 7)

        /** Six times FF, then the card's address sixteen times (102 bytes). */
        fun magicPacket(mac: String): ByteArray? {
            val bytes = mac.split(':', '-').map { it.toIntOrNull(16)?.toByte() ?: return null }
            if (bytes.size != 6) return null
            return ByteArray(6) { 0xFF.toByte() } + ByteArray(6 * 16) { bytes[it % 6] }
        }
    }
}
