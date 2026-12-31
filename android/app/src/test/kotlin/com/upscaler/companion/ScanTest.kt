package com.upscaler.companion

import com.upscaler.companion.data.Corners
import com.upscaler.companion.data.Quad
import com.upscaler.companion.data.Spot
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Test
import java.io.File
import kotlin.math.hypot
import kotlin.random.Random

/** Finding an old photo on a table, and what is done with its corners. */
class ScanTest {
    private fun off(a: Quad, b: Quad) = a.corners.zip(b.corners).maxOf { (p, q) -> hypot(p.x - q.x, p.y - q.y) }

    private fun inside(q: Quad, x: Float, y: Float, border: Float = 0f): Boolean = (0..3).all { i ->
        val (a, b) = q.corners[i] to q.corners[(i + 1) % 4]
        val length = hypot(b.x - a.x, b.y - a.y)
        ((b.x - a.x) * (y - a.y) - (b.y - a.y) * (x - a.x)) / length > border
    }

    /** A table with grain, and on it a photo with a white border and things in it. */
    private fun table(q: Quad, w: Int, h: Int, table: Int = 90, paper: Int = 225): IntArray {
        val random = Random(4)
        return IntArray(w * h) { i ->
            val (x, y) = (i % w) / (w - 1f) to (i / w) / (h - 1f)
            val v = when {
                !inside(q, x, y) -> table + (if ((y * 40).toInt() % 3 == 0) 6 else 0)
                !inside(q, x, y, 0.03f) -> paper
                hypot(x - 0.5f, y - 0.5f) < 0.1f -> 40
                y > 0.55f -> 120
                else -> 170
            } + random.nextInt(-5, 6)
            (255 shl 24) or (v shl 16) or (v shl 8) or v
        }
    }

    @Test
    fun aPhotoOnATableIsFoundAlsoWhenItIsCrooked() {
        val straight = Quad(listOf(Spot(0.2f, 0.15f), Spot(0.8f, 0.15f), Spot(0.8f, 0.85f), Spot(0.2f, 0.85f)))
        val crooked = Quad(listOf(Spot(0.17f, 0.2f), Spot(0.78f, 0.12f), Spot(0.88f, 0.8f), Spot(0.12f, 0.88f)))
        for (q in listOf(straight, crooked)) for ((w, h) in listOf(192 to 256, 256 to 192)) {
            val found = Corners.find(table(q, w, h), w, h)
            assertTrue("$found", found != null && off(found, q) < 0.025f)
        }
    }

    @Test
    fun withoutAPhotoNothingIsMadeUp() {
        val random = Random(1)
        assertNull(Corners.find(IntArray(256 * 192) { 0xff777777.toInt() }, 256, 192))
        assertNull(Corners.find(IntArray(256 * 192) { random.nextInt() }, 256, 192))
        assertNull(Corners.find(IntArray(100), 10, 10))
    }

    @Test
    fun cornersTurnWithThePicture() {
        val q = Quad(listOf(Spot(0.1f, 0.2f), Spot(0.8f, 0.2f), Spot(0.8f, 0.7f), Spot(0.1f, 0.7f)))
        val once = q.turned()
        // What was bottom left is now top left.
        assertEquals(0.3f, once.corners[0].x, 1e-5f)
        assertEquals(0.1f, once.corners[0].y, 1e-5f)
        assertTrue(once.isUsable)
        assertTrue(off(q, once.turned().turned().turned()) < 1e-5f)
        assertEquals(700 to 250, q.size(1000, 500))
        assertEquals(250 to 700, once.size(500, 1000))
    }

    @Test
    fun crossedCornersAreRefused() {
        val q = Quad.DEFAULT
        assertTrue(q.isUsable)
        assertFalse(q.with(0, Spot(0.95f, 0.95f)).isUsable)
        assertFalse(Quad(listOf(1, 0, 2, 3).map { q.corners[it] }).isUsable)
        assertEquals(Spot(1f, 0f), q.with(1, Spot(3f, -2f)).corners[1])
    }

    /** Real pictures on made-up tables: `<n>.rgb` with width, height and eight corners in `<n>.txt`. */
    @Test
    fun itFindsMostOfManyPhotos() {
        val dir = System.getenv("SCAN_TEST_PICTURES")?.let(::File)
        assumeTrue(dir != null)
        val results = dir!!.listFiles { f -> f.name.endsWith(".txt") }!!.sorted().map { f ->
            val n = f.readText().trim().split(' ')
            val (w, h) = n[0].toInt() to n[1].toInt()
            val q = Quad(n.drop(2).map { it.toFloat() }.chunked(2).map { Spot(it[0], it[1]) })
            val b = File(dir, f.nameWithoutExtension + ".rgb").readBytes()
            val argb = IntArray(w * h) { i -> (255 shl 24) or ((b[3 * i].toInt() and 255) shl 16) or ((b[3 * i + 1].toInt() and 255) shl 8) or (b[3 * i + 2].toInt() and 255) }
            val start = System.nanoTime()
            val found = Corners.find(argb, w, h)
            Triple(f.nameWithoutExtension, found?.let { off(it, q) }, (System.nanoTime() - start) / 1e6)
        }
        val good = results.count { (it.second ?: 1f) < 0.03f }
        File(dir, "result.log").writeText("$good of ${results.size} within 3 %, none: ${results.count { it.second == null }}, ${results.map { it.third }.average()} ms\n" + results.filter { (it.second ?: 1f) >= 0.03f }.joinToString("\n"))
        assertTrue("$good of ${results.size}", good >= results.size * 0.8)
    }
}
