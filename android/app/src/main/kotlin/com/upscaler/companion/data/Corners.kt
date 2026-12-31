package com.upscaler.companion.data

import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.cos
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt
import kotlin.math.sin
import kotlin.math.sqrt

/** A place in a picture, from 0 to 1 of its width and height. */
data class Spot(val x: Float, val y: Float)

/** The four corners of a photo, clockwise from the top left. */
data class Quad(val corners: List<Spot>) {
    init {
        require(corners.size == 4)
    }

    /** The same corners once the picture was turned a quarter to the right. */
    fun turned() = Quad(listOf(3, 0, 1, 2).map { Spot(1 - corners[it].y, corners[it].x) })

    fun with(i: Int, spot: Spot) = Quad(corners.mapIndexed { j, c -> if (j == i) Spot(spot.x.coerceIn(0f, 1f), spot.y.coerceIn(0f, 1f)) else c })

    /** Whether a photo can be cut out along these corners: they go round once, without a dent. */
    val isUsable: Boolean
        get() = (0..3).all { i ->
            val (a, b, c) = listOf(corners[i], corners[(i + 1) % 4], corners[(i + 2) % 4])
            (b.x - a.x) * (c.y - b.y) - (b.y - a.y) * (c.x - b.x) > 0.002f
        }

    /** How large the straightened photo gets, in pixels of a [width] × [height] picture: nothing is lost. */
    fun size(width: Int, height: Int): Pair<Int, Int> {
        fun side(a: Int, b: Int) = hypot((corners[a].x - corners[b].x) * width, (corners[a].y - corners[b].y) * height)
        return max(1, max(side(0, 1), side(3, 2)).roundToInt()) to max(1, max(side(0, 3), side(1, 2)).roundToInt())
    }

    companion object {
        /** Where to start when no photo was found. */
        val DEFAULT = Quad(listOf(Spot(0.1f, 0.1f), Spot(0.9f, 0.1f), Spot(0.9f, 0.9f), Spot(0.1f, 0.9f)))
    }
}

/**
 * Finds a photo that lies on a table: the four straight lines that hold most of a frame together.
 * Works on a small copy of the picture, [LONG] pixels at most.
 */
object Corners {
    const val LONG = 256
    private const val ANGLES = 180

    /** So many lines each way are tried with each other. */
    private const val LINES = 12

    /** At least this much of a frame has to be there. */
    private const val ENOUGH = 0.5f

    /** A photo fills at least this much of the picture, each way. */
    private const val SMALLEST = 0.12f

    /** All points where x·cos + y·sin = [rho]. */
    private class Line(val angle: Int, val rho: Float) {
        val c = COS[angle]
        val s = SIN[angle]

        fun cross(o: Line): Pair<Float, Float>? {
            val d = c * o.s - s * o.c
            return if (abs(d) < 0.2f) null else (rho * o.s - o.rho * s) / d to (o.rho * c - rho * o.c) / d
        }
    }

    private val COS = FloatArray(ANGLES) { cos(it * PI / ANGLES).toFloat() }
    private val SIN = FloatArray(ANGLES) { sin(it * PI / ANGLES).toFloat() }

    /** The corners of the photo in [argb], or null if none stands out. */
    fun find(argb: IntArray, width: Int, height: Int): Quad? {
        if (width < 32 || height < 32 || argb.size < width * height) return null
        return Search(argb, width, height).best()
    }

    private class Search(argb: IntArray, private val w: Int, private val h: Int) {
        private val dx = FloatArray(w * h)
        private val dy = FloatArray(w * h)
        private val strength = FloatArray(w * h)
        private val strong: Float

        init {
            // The table may be as bright as the photo, but of another colour.
            for (shift in listOf(16, 8, 0)) {
                val v = soft(soft(FloatArray(w * h) { ((argb[it] shr shift) and 255).toFloat() }))
                for (y in 1 until h - 1) for (x in 1 until w - 1) {
                    val i = y * w + x
                    val gx = v[i + 1 - w] + 2 * v[i + 1] + v[i + 1 + w] - v[i - 1 - w] - 2 * v[i - 1] - v[i - 1 + w]
                    val gy = v[i + w - 1] + 2 * v[i + w] + v[i + w + 1] - v[i - w - 1] - 2 * v[i - w] - v[i - w + 1]
                    val s = sqrt(gx * gx + gy * gy)
                    if (s > strength[i]) {
                        strength[i] = s
                        dx[i] = gx / s
                        dy[i] = gy / s
                    }
                }
            }
            // An edge is what stands out here, whether the light is good or bad.
            val sorted = strength.sortedArray()
            strong = max(12f, sorted[sorted.size * 7 / 10])
        }

        private fun soft(v: FloatArray): FloatArray {
            val out = v.copyOf()
            for (y in 1 until h - 1) for (x in 1 until w - 1) {
                val i = y * w + x
                out[i] = (4 * v[i] + 2 * (v[i - 1] + v[i + 1] + v[i - w] + v[i + w]) + v[i - w - 1] + v[i - w + 1] + v[i + w - 1] + v[i + w + 1]) / 16
            }
            return out
        }

        private fun lines(): List<Line> {
            val far = hypot(w.toFloat(), h.toFloat()).toInt() + 2
            val rows = 2 * far + 1
            val votes = FloatArray(ANGLES * rows)
            for (y in 1 until h - 1) for (x in 1 until w - 1) {
                val i = y * w + x
                if (strength[i] < strong) continue
                val weight = min(strength[i], 4 * strong) / strong
                val across = (Math.toDegrees(kotlin.math.atan2(dy[i], dx[i]).toDouble()) * ANGLES / 180).roundToInt()
                for (off in -3..3) {
                    val a = Math.floorMod(across + off, ANGLES)
                    votes[a * rows + (x * COS[a] + y * SIN[a]).roundToInt() + far] += weight
                }
            }
            val found = mutableListOf<Line>()
            var upright = 0
            var level = 0
            for (i in votes.indices.filter { votes[it] > w / 6f }.sortedByDescending { votes[it] }) {
                val angle = i / rows
                val rho = (i % rows - far).toFloat()
                val isUpright = angle < 45 || angle > 135
                if ((if (isUpright) upright else level) >= LINES) continue
                // Not one that is nearly there already. At 0 and 180 degrees, rho changes its sign.
                if (found.any { o ->
                        val apart = abs(o.angle - angle)
                        (apart <= 5 && abs(o.rho - rho) <= 5) || (apart >= ANGLES - 5 && abs(o.rho + rho) <= 5)
                    }
                ) continue
                found += Line(angle, rho)
                if (isUpright) upright++ else level++
                if (upright >= LINES && level >= LINES) break
            }
            return found
        }

        /** Whether there is an edge at a place, along a line with the normal ([nx], [ny]). */
        private fun isEdge(x: Float, y: Float, nx: Float, ny: Float): Boolean {
            for (off in -1..1) {
                val px = (x + off * nx).roundToInt()
                val py = (y + off * ny).roundToInt()
                if (px !in 1 until w - 1 || py !in 1 until h - 1) continue
                val i = py * w + px
                if (strength[i] >= strong && abs(dx[i] * nx + dy[i] * ny) > 0.9f) return true
            }
            return false
        }

        /** How much of the way from [a] to [b] is an edge, less what goes on beyond the corners. */
        private fun support(a: Pair<Float, Float>, b: Pair<Float, Float>): Float {
            val (lx, ly) = b.first - a.first to b.second - a.second
            val length = hypot(lx, ly)
            val (nx, ny) = -ly / length to lx / length
            fun share(from: Float, to: Float): Float {
                val n = max(3, ((to - from) * length / 2).toInt())
                return (0..n).count { k -> (from + (to - from) * k / n).let { t -> isEdge(a.first + t * lx, a.second + t * ly, nx, ny) } } / (n + 1f)
            }
            return share(0.03f, 0.97f) - 0.25f * (share(-0.15f, -0.04f) + share(1.04f, 1.15f)) / 2
        }

        fun best(): Quad? {
            val (upright, level) = lines().partition { it.angle < 45 || it.angle > 135 }
            fun Line.xAt(y: Float) = (rho - y * s) / c
            fun Line.yAt(x: Float) = (rho - x * c) / s
            val columns = upright.sortedBy { it.xAt(h / 2f) }
            val rows = level.sortedBy { it.yAt(w / 2f) }
            var best: List<Pair<Float, Float>>? = null
            var bestScore = 0f
            for (l in columns.indices) for (r in l + 1 until columns.size) {
                if (columns[r].xAt(h / 2f) - columns[l].xAt(h / 2f) < w * SMALLEST) continue
                for (t in rows.indices) for (b in t + 1 until rows.size) {
                    if (rows[b].yAt(w / 2f) - rows[t].yAt(w / 2f) < h * SMALLEST) continue
                    val points = listOf(columns[l] to rows[t], columns[r] to rows[t], columns[r] to rows[b], columns[l] to rows[b]).map { (p, q) -> p.cross(q) }.filterNotNull()
                    if (points.size < 4 || points.any { (x, y) -> x < -0.03f * w || x > 1.03f * w || y < -0.03f * h || y > 1.03f * h }) continue
                    val sides = (0..3).map { i -> support(points[i], points[(i + 1) % 4]) }
                    val whole = sides.sum() / 4
                    if (sides.min() < 0.25f || whole < ENOUGH) continue
                    val area = abs((0..3).sumOf { i -> (points[i].first * points[(i + 1) % 4].second - points[(i + 1) % 4].first * points[i].second).toDouble() }.toFloat()) / 2 / (w * h)
                    val score = whole * (0.8f + 0.2f * sqrt(area)) * (0.7f + 0.3f * sides.min())
                    if (score > bestScore) {
                        best = points
                        bestScore = score
                    }
                }
            }
            val corners = paper(best ?: return null)
            return Quad(corners.map { (x, y) -> Spot((x / (w - 1)).coerceIn(0f, 1f), (y / (h - 1)).coerceIn(0f, 1f)) }).takeIf { it.isUsable }
        }

        /** How clear an edge is from [a] to [b], and how much of the way there is one. */
        private fun clearness(a: Pair<Float, Float>, b: Pair<Float, Float>, nx: Float, ny: Float): Pair<Float, Float> {
            val n = max(8, (hypot(b.first - a.first, b.second - a.second) / 2).toInt())
            var sum = 0f
            var there = 0
            for (k in 1 until n) {
                val x = (a.first + (b.first - a.first) * k / n).roundToInt()
                val y = (a.second + (b.second - a.second) * k / n).roundToInt()
                if (x !in 0 until w || y !in 0 until h) continue
                val i = y * w + x
                if (strength[i] < strong || abs(dx[i] * nx + dy[i] * ny) < 0.9f) continue
                sum += min(strength[i], 6 * strong)
                there++
            }
            return sum / (n - 1) to there / (n - 1f)
        }

        /**
         * Old photos often have a white border, which belongs to them: where there is one more
         * clear edge just outside, that is the edge of the paper.
         */
        private fun paper(points: List<Pair<Float, Float>>): List<Pair<Float, Float>> {
            val reach = (0.09f * hypot(points[2].first - points[0].first, points[2].second - points[0].second)).roundToInt().coerceIn(4, 20)
            val sides = (0..3).map { i ->
                val (a, b) = points[i] to points[(i + 1) % 4]
                val length = hypot(b.first - a.first, b.second - a.second)
                val (nx, ny) = (b.second - a.second) / length to -(b.first - a.first) / length
                fun moved(da: Int, db: Int) = (a.first + da * nx to a.second + da * ny) to (b.first + db * nx to b.second + db * ny)
                var near = moved(0, 0) to 0f
                var far = near
                for (da in -2..reach) for (db in max(-2, da - 5)..min(reach, da + 5)) {
                    val side = moved(da, db)
                    val (clear, there) = clearness(side.first, side.second, nx, ny)
                    if (da + db < 6) {
                        if (clear > near.second) near = side to clear
                    } else if (there > 0.7f && clear > far.second) {
                        far = side to clear
                    }
                }
                if (far.second > 0.5f * near.second) far.first else near.first
            }
            return (0..3).map { i -> meet(sides[(i + 3) % 4], sides[i]) ?: points[i] }
        }

        private fun meet(p: Pair<Pair<Float, Float>, Pair<Float, Float>>, q: Pair<Pair<Float, Float>, Pair<Float, Float>>): Pair<Float, Float>? {
            val (px, py) = p.second.first - p.first.first to p.second.second - p.first.second
            val (qx, qy) = q.second.first - q.first.first to q.second.second - q.first.second
            val d = px * qy - py * qx
            if (abs(d) < 1e-3f) return null
            val t = ((q.first.first - p.first.first) * qy - (q.first.second - p.first.second) * qx) / d
            return p.first.first + t * px to p.first.second + t * py
        }
    }
}
