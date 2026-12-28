package com.upscaler.companion.data

import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.security.MessageDigest
import java.util.UUID

/** Where the paired PC takes a wake signal. */
data class WakeTarget(val mac: String, val broadcast: String)

/** This phone's own settings, and what was last known about the paired PC. */
class AppPrefs(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences("upscaler_settings", Context.MODE_PRIVATE)

    /** Names this installation to the PC, which keeps each phone's finished items apart. */
    val phoneId: String = prefs.getString("phone_id", null)
        ?: UUID.randomUUID().toString().also { prefs.edit().putString("phone_id", it).apply() }

    /** What the PC calls this phone where other phones can see it. */
    val phoneTag: String = phoneTagOf(phoneId)

    private val _autoSave = MutableStateFlow(prefs.getBoolean("auto_save", false))
    val autoSave: StateFlow<Boolean> = _autoSave.asStateFlow()

    private val _wakePc = MutableStateFlow(prefs.getBoolean("wake_pc", false))
    val wakePc: StateFlow<Boolean> = _wakePc.asStateFlow()

    private val _wish = MutableStateFlow(Wish.fromWire(prefs.getString("wish_style", null), prefs.getString("wish_size", null)))

    /** The style and size last chosen for Auto-upscale. */
    val wish: StateFlow<Wish> = _wish.asStateFlow()

    private val _features = MutableStateFlow(prefs.getStringSet("features", emptySet()).orEmpty().toSet())

    /** What the paired PC's version can do. Empty until it was reached once. */
    val features: StateFlow<Set<String>> = _features.asStateFlow()

    private val _wakeTarget = MutableStateFlow(
        prefs.getString("wake_mac", null)?.let { WakeTarget(it, prefs.getString("wake_broadcast", "").orEmpty()) }
    )
    val wakeTarget: StateFlow<WakeTarget?> = _wakeTarget.asStateFlow()

    /** Whether notifications were asked for: once is enough. */
    var askedNotifications: Boolean
        get() = prefs.getBoolean("asked_notifications", false)
        set(v) = prefs.edit().putBoolean("asked_notifications", v).apply()

    fun setAutoSave(on: Boolean) {
        prefs.edit().putBoolean("auto_save", on).apply()
        _autoSave.value = on
    }

    fun setWish(wish: Wish) {
        prefs.edit().putString("wish_style", wish.style?.wire).putString("wish_size", wish.size?.wire).apply()
        _wish.value = wish
    }

    /** What to send along with [mode]: only what the user could see and choose there. */
    fun wishFor(mode: IngestMode): Wish = if (offersWishes(mode, features.value)) wish.value else Wish()

    fun setWakePc(on: Boolean) {
        prefs.edit().putBoolean("wake_pc", on).apply()
        _wakePc.value = on
    }

    fun remember(health: PcHealth) {
        // A PC that doesn't know its card's address just now had it before.
        val wake = health.wake ?: _wakeTarget.value
        prefs.edit()
            .putStringSet("features", health.features)
            .putString("wake_mac", wake?.mac)
            .putString("wake_broadcast", wake?.broadcast)
            .apply()
        _features.value = health.features
        _wakeTarget.value = wake
    }

    /** Another PC was paired. */
    fun forgetPc() {
        prefs.edit().remove("features").remove("wake_mac").remove("wake_broadcast").apply()
        _features.value = emptySet()
        _wakeTarget.value = null
    }

    companion object {
        const val LIBRARY = "library"
        const val PLAYLIST = "playlist"
        const val FOLLOW = "follow"
        const val RESUME = "resume"
        const val WISHES = "wishes"

        /** Pictures from a description, or a photo with a request. */
        const val MAKE = "make"

        /** Video clips and animated photos via Cubiculum. */
        const val MAKE_CLIP = "make_clip"

        /** Inpainting mask brush for photo edits. */
        const val MAKE_MASK = "make_mask"

        /** Post-generation AI upscaling / frame smoothing finish pass. */
        const val FINISH = "finish"

        /** Browsing Cubiculum's full local gallery from the phone. */
        const val CUBICULUM_GALLERY = "cubiculum_gallery"

        /** Contextual Cubiculum model inventory per creation slot. */
        const val CUBICULUM_MODELS = "cubiculum_models"

        /** Multi-reference (@1..@4) photo uploads for Picture and Edit creation. */
        const val MAKE_REFS = "make_refs"

        /** Remote URL source ingest for Edit and Animate creation. */
        const val MAKE_URL = "make_url"

        /** Post-generation face restoration pass. */
        const val FACES = "faces"

        /** Pages with pictures to choose from. */
        const val GALLERY = "gallery"

        fun offersWishes(mode: IngestMode, features: Set<String>) = mode == IngestMode.UPSCALE && WISHES in features

        /** The same as `phone_tag` in library.rs. */
        fun phoneTagOf(id: String): String = MessageDigest.getInstance("SHA-256")
            .digest(id.toByteArray(Charsets.UTF_8)).take(8).joinToString("") { "%02x".format(it) }
    }
}
