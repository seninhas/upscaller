package com.upscaler.companion.bubble

import kotlin.math.roundToInt

/**
 * Where the bubble rests: on one side of the screen, some way down it. Kept as a fraction so it
 * survives rotation and different screen sizes.
 */
data class BubblePosition(val onRight: Boolean = true, val down: Float = 0.35f) {
    /** The top-left corner for a bubble of [size] resting in an area of [width] × [height]. */
    fun toXy(width: Int, height: Int, size: Int): Pair<Int, Int> {
        val x = if (onRight) (width - size).coerceAtLeast(0) else 0
        val y = ((height - size).coerceAtLeast(0) * down.coerceIn(0f, 1f)).roundToInt()
        return x to y
    }

    companion object {
        /** The resting place nearest to a bubble dropped with its top-left corner at [x], [y]. */
        fun nearest(x: Int, y: Int, width: Int, height: Int, size: Int): BubblePosition {
            val room = (height - size).coerceAtLeast(1)
            return BubblePosition(
                onRight = x + size / 2 >= width / 2,
                down = (y.toFloat() / room).coerceIn(0f, 1f),
            )
        }
    }
}
