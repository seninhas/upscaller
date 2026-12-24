package com.upscaler.companion

import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.unit.IntRect
import androidx.compose.ui.unit.IntSize
import com.upscaler.companion.ui.Fit
import com.upscaler.companion.ui.Zoom
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ZoomTest {
    private val phone = IntSize(1080, 2400)

    @Test
    fun aPictureStaysInItsBounds() {
        val fit = Fit(phone, IntSize(7680, 4320))
        // Nothing to drag, and nothing smaller, while it fits.
        assertEquals(Zoom(), fit.change(Zoom(), 0.3f, pan = Offset(200f, 90f)))
        // At 2x the width sticks out by half a screen on each side; the height still fits.
        val z = fit.change(Zoom(), 2f, pan = Offset(5000f, 5000f))
        assertEquals(540f, z.offset.x, 0.1f)
        assertEquals(0f, z.offset.y, 0f)
        assertEquals(fit.maxScale, fit.change(z, 1000f).scale, 0f)
        // Back out, and it is in the middle again.
        assertEquals(Zoom(), fit.change(z, 0.01f))
    }

    @Test
    fun whatIsUnderTheFingersStaysThere() {
        val fit = Fit(phone, IntSize(4000, 8000))
        val at = Offset(200f, -300f)
        val before = Zoom(2f, Offset(30f, 40f))
        val after = fit.change(before, 1.5f, at)
        assertEquals((at.x - before.offset.x) / before.scale, (at.x - after.offset.x) / after.scale, 0.01f)
        assertEquals((at.y - before.offset.y) / before.scale, (at.y - after.offset.y) / after.scale, 0.01f)
    }

    @Test
    fun aDoubleTapShowsRealPixelsWhereThatIsClose() {
        assertEquals(1f / Fit(phone, IntSize(4320, 4320)).ratio, Fit(phone, IntSize(4320, 4320)).tapScale, 0.001f)
        assertEquals(2.5f, Fit(phone, IntSize(400, 300)).tapScale, 0f)
        assertEquals(6f, Fit(phone, IntSize(16384, 16384)).tapScale, 0f)
        // Single pixels can be seen in any size.
        val huge = Fit(phone, IntSize(16384, 16384))
        assertEquals(3f, huge.ratio * huge.maxScale, 0.01f)
    }

    @Test
    fun whatIsReadCoversTheScreen() {
        for (picture in listOf(IntSize(7680, 4320), IntSize(4320, 7680), IntSize(16384, 16384), IntSize(300, 200), IntSize(16384, 500))) {
            val fit = Fit(phone, picture)
            for (scale in listOf(1f, 1.7f, 4f, fit.maxScale)) for (pan in listOf(Offset.Zero, Offset(400f, -700f), Offset(-9e5f, 9e5f))) {
                val z = fit.change(Zoom(), scale, pan = pan)
                val part = fit.visible(z)
                assertTrue("$picture $z $part", part.left >= 0 && part.top >= 0 && part.right <= picture.width && part.bottom <= picture.height && part.width > 0 && part.height > 0)
                val (corner, size) = fit.onScreen(z, part)
                val (whole, wholeSize) = fit.onScreen(z, IntRect(0, 0, picture.width, picture.height))
                assertTrue(corner.x <= maxOf(0f, whole.x) + 0.5f && corner.y <= maxOf(0f, whole.y) + 0.5f)
                assertTrue(corner.x + size.x >= minOf(1080f, whole.x + wholeSize.x) - 0.5f)
                assertTrue(corner.y + size.y >= minOf(2400f, whole.y + wholeSize.y) - 0.5f)
            }
        }
    }

    @Test
    fun itIsSharpWithoutFillingTheMemory() {
        for (view in listOf(phone, IntSize(1440, 3120), IntSize(2560, 1600))) for (side in listOf(1000, 4320, 7680, 16384)) {
            val fit = Fit(view, IntSize(side, side))
            var z = Zoom()
            while (z.scale < fit.maxScale) {
                z = fit.change(z, 1.3f)
                val part = fit.visible(z)
                val s = fit.sample(z, part)
                val (w, h) = part.width / s to part.height / s
                assertTrue("$side $z: $w x $h", w.toLong() * h <= Fit.MAX_PIXELS && maxOf(w, h) <= 4096)
                // About a pixel of what is read for each on the screen (the limits cost up to a third), or all the picture has.
                assertTrue("$side $z: every ${s}th", s == 1 || 1f / s >= fit.ratio * z.scale * 0.65f)
            }
        }
        // All of a very large picture, for formats that can't be read in parts.
        assertEquals(8, Fit.sampleWithin(IntSize(16384, 16384), Fit.MAX_PIXELS))
        assertEquals(1, Fit.sampleWithin(IntSize(3840, 2160), Fit.MAX_PIXELS))
    }
}
