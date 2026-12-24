package com.upscaler.companion.bubble

import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** Whether the floating bubble is turned on, and where it was left. */
class BubblePrefs(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences("upscaler_bubble_prefs", Context.MODE_PRIVATE)
    private val _enabled = MutableStateFlow(prefs.getBoolean(KEY_ENABLED, false))
    val enabled: StateFlow<Boolean> = _enabled.asStateFlow()

    fun setEnabled(on: Boolean) {
        prefs.edit().putBoolean(KEY_ENABLED, on).apply()
        _enabled.value = on
    }

    var position: BubblePosition
        get() = BubblePosition(prefs.getBoolean(KEY_RIGHT, true), prefs.getFloat(KEY_DOWN, BubblePosition().down))
        set(value) = prefs.edit().putBoolean(KEY_RIGHT, value.onRight).putFloat(KEY_DOWN, value.down).apply()

    companion object {
        private const val KEY_ENABLED = "enabled"
        private const val KEY_RIGHT = "on_right"
        private const val KEY_DOWN = "down"
    }
}
