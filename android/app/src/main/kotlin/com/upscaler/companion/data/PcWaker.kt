package com.upscaler.companion.data

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress

/** Wakes the PC from sleep with a "magic packet", which its network card listens for. */
class PcWaker(private val api: ApiClient, private val diag: DiagLog) {

    /** Sends the signal until the PC answers, for up to [timeoutMs]. */
    suspend fun wake(cfg: ServerConfig, target: WakeTarget, timeoutMs: Long = 45_000): Boolean {
        val packet = magicPacket(target.mac) ?: return false
        diag.add("Waking the PC")
        val start = System.nanoTime()
        fun elapsedMs() = (System.nanoTime() - start) / 1_000_000
        while (elapsedMs() < timeoutMs) {
            send(packet, listOf(target.broadcast, "255.255.255.255", cfg.host))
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
                    // One address may have no route: the others may still work.
                    runCatching { socket.send(DatagramPacket(packet, packet.size, InetAddress.getByName(host), 9)) }
                }
            }
        }
    }

    companion object {
        /** Six times FF, then the card's address sixteen times. */
        fun magicPacket(mac: String): ByteArray? {
            val bytes = mac.split(':', '-').map { it.toIntOrNull(16)?.toByte() ?: return null }
            if (bytes.size != 6) return null
            return ByteArray(6) { 0xFF.toByte() } + ByteArray(6 * 16) { bytes[it % 6] }
        }
    }
}
