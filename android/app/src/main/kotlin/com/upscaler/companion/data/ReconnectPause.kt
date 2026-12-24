package com.upscaler.companion.data

/** How long to wait before looking for the PC again: a little longer each time it isn't there. */
class ReconnectPause {
    @Volatile
    private var last = 0L

    fun next(): Long {
        last = if (last == 0L) FIRST else minOf(last * 3 / 2, LONGEST)
        return last
    }

    /** The PC was there. */
    fun reset() {
        last = 0
    }

    private companion object {
        const val FIRST = 4_000L
        const val LONGEST = 30_000L
    }
}
