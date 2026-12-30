package com.upscaler.companion

import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.ui.ManualConfigValidation
import com.upscaler.companion.ui.computeSplitCenterSnap
import com.upscaler.companion.ui.extractTightLuminance
import com.upscaler.companion.ui.filmFitLabel
import com.upscaler.companion.ui.validateAndBuildManualConfig
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class UiHardeningTest {
    @Test
    fun extractTightLuminanceStripsRowStridePaddingAndShortFinalRow() {
        // 4x3 frame with 8-byte rowStride and a short final row (only 4 bytes on last row, as CameraX often delivers).
        val padded = byteArrayOf(
            1, 2, 3, 4, 99, 99, 99, 99,
            5, 6, 7, 8, 99, 99, 99, 99,
            9, 10, 11, 12,
        )
        val tight = extractTightLuminance(padded, width = 4, height = 3, rowStride = 8, pixelStride = 1)
        assertArrayEquals(byteArrayOf(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12), tight)

        // Pixel-strided plane (pixelStride = 2)
        val interleaved = byteArrayOf(
            10, 0, 20, 0, 30, 0, 0, 0,
            40, 0, 50, 0, 60, 0,
        )
        val tightInterleaved = extractTightLuminance(interleaved, width = 3, height = 2, rowStride = 8, pixelStride = 2)
        assertArrayEquals(byteArrayOf(10, 20, 30, 40, 50, 60), tightInterleaved)

        // Exact tight plane fast-path returns the exact bytes.
        val exact = byteArrayOf(1, 2, 3, 4)
        assertArrayEquals(exact, extractTightLuminance(exact, width = 2, height = 2, rowStride = 2, pixelStride = 1))
    }

    @Test
    fun manualConfigValidationRejectsBadInputsAndClearsStalePinOnHostChange() {
        val current = ServerConfig(
            lanHost = "192.168.1.10",
            port = 7865,
            token = "0123456789abcdef",
            tailscaleHost = "100.64.1.2",
            spkiSha256 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        )

        // Rejects non-RFC-1918 public host
        assertTrue(validateAndBuildManualConfig(current, "8.8.8.8", "7865", current.token) is ManualConfigValidation.Invalid)

        // Rejects invalid / out-of-range ports
        assertTrue(validateAndBuildManualConfig(current, "192.168.1.10", "0", current.token) is ManualConfigValidation.Invalid)
        assertTrue(validateAndBuildManualConfig(current, "192.168.1.10", "65536", current.token) is ManualConfigValidation.Invalid)
        assertTrue(validateAndBuildManualConfig(current, "192.168.1.10", "abc", current.token) is ManualConfigValidation.Invalid)

        // Rejects short token (< 16 chars)
        assertTrue(validateAndBuildManualConfig(current, "192.168.1.10", "7865", "short-token") is ManualConfigValidation.Invalid)

        // Keeping same host & token preserves spkiSha256 and tailscaleHost when changing port
        val sameHost = validateAndBuildManualConfig(current, "192.168.1.10", "7866", current.token)
        assertTrue(sameHost is ManualConfigValidation.Valid)
        val sameCfg = (sameHost as ManualConfigValidation.Valid).config
        assertEquals(7866, sameCfg.port)
        assertEquals(current.spkiSha256, sameCfg.spkiSha256)
        assertEquals(current.tailscaleHost, sameCfg.tailscaleHost)

        // Switching to a different host IP clears stale spkiSha256 and tailscaleHost
        val newHost = validateAndBuildManualConfig(current, "192.168.1.42", "7865", current.token)
        assertTrue(newHost is ManualConfigValidation.Valid)
        val newCfg = (newHost as ManualConfigValidation.Valid).config
        assertEquals("192.168.1.42", newCfg.lanHost)
        assertNull(newCfg.spkiSha256)
        assertNull(newCfg.tailscaleHost)
    }

    @Test
    fun splitCompareCenterSnapSnapsWithOneShotHapticHysteresis() {
        // Outside center band: exact fraction, no tick
        val (f1, c1, t1) = computeSplitCenterSnap(0.30f, wasInCenter = false)
        assertEquals(0.30f, f1, 0.0001f)
        assertFalse(c1)
        assertFalse(t1)

        // Entering center band (0.48..0.52): snaps to 0.5f and ticks once
        val (f2, c2, t2) = computeSplitCenterSnap(0.49f, wasInCenter = false)
        assertEquals(0.50f, f2, 0.0001f)
        assertTrue(c2)
        assertTrue(t2)

        // Remaining inside center band: stays snapped at 0.5f without repeating haptic tick
        val (f3, c3, t3) = computeSplitCenterSnap(0.51f, wasInCenter = true)
        assertEquals(0.50f, f3, 0.0001f)
        assertTrue(c3)
        assertFalse(t3)

        // Clamps extreme bounds to 0.05..0.95
        assertEquals(0.05f, computeSplitCenterSnap(-0.2f, false).first, 0.0001f)
        assertEquals(0.95f, computeSplitCenterSnap(1.4f, false).first, 0.0001f)

        // Film fit label parity
        assertEquals("GOOD", filmFitLabel("Good"))
        assertEquals("OUT OF DATE", filmFitLabel("OutOfDate"))
        assertEquals("CHANGED", filmFitLabel("Changed"))
        assertEquals("MISSING", filmFitLabel("Missing"))
    }
}
