package com.upscaler.companion.data

import android.content.Context
import android.content.SharedPreferences
import com.upscaler.companion.work.WidgetState
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONArray
import org.json.JSONObject
import java.security.MessageDigest
import java.util.UUID

/** Where the paired PC takes a wake signal, plus optional Modern Standby (`S0ix`) status & hint. */
data class WakeTarget(
    val mac: String?,
    val broadcast: String?,
    val status: String? = null,
    val hint: String? = null,
) {
    val canWake: Boolean get() = !mac.isNullOrBlank()
}

/** This phone's own settings, and what was last known about the paired PC. */
class AppPrefs internal constructor(
    private val prefs: SharedPreferences,
) {
    constructor(context: Context) : this(
        context.applicationContext.getSharedPreferences("upscaler_settings", Context.MODE_PRIVATE)
    )

    /** Names this installation to the PC, which keeps each phone's finished items apart. */
    val phoneId: String = prefs.getString("phone_id", null)
        ?: UUID.randomUUID().toString().also { prefs.edit().putString("phone_id", it).apply() }

    /** What the PC calls this phone where other phones can see it. */
    val phoneTag: String = phoneTagOf(phoneId)

    private val _autoSave = MutableStateFlow(prefs.getBoolean("auto_save", false))
    val autoSave: StateFlow<Boolean> = _autoSave.asStateFlow()

    private val _receive = MutableStateFlow(prefs.getBoolean("receive", true))

    /** Whether what the PC sends to this phone is fetched. */
    val receive: StateFlow<Boolean> = _receive.asStateFlow()

    private val _received = MutableStateFlow(Received.list(prefs.getString("received", null)))

    /** What came from the PC, newest first. */
    val received: StateFlow<List<Received>> = _received.asStateFlow()

    private val _backup = MutableStateFlow(prefs.getBoolean("backup", false))

    /** Whether new pictures and videos of this phone are copied to the PC. */
    val backup: StateFlow<Boolean> = _backup.asStateFlow()

    private val _backupSince = MutableStateFlow(prefs.getLong("backup_since", 0))

    /** Only what was added after this, in seconds; 0 for everything. */
    val backupSince: StateFlow<Long> = _backupSince.asStateFlow()

    private val _backupCharging = MutableStateFlow(prefs.getBoolean("backup_charging", false))
    val backupCharging: StateFlow<Boolean> = _backupCharging.asStateFlow()

    private val _backupNote = MutableStateFlow(BackupNote.parse(prefs.getString("backup_note", null)))
    val backupNote: StateFlow<BackupNote> = _backupNote.asStateFlow()

    private val _widgetHides = MutableStateFlow(prefs.getBoolean("widget_hides", false))

    /** Whether the widget keeps names and pictures to itself. */
    val widgetHides: StateFlow<Boolean> = _widgetHides.asStateFlow()

    /** What the widget last said. */
    var widget: WidgetState = WidgetState.parse(prefs.getString("widget", null))
        set(v) {
            field = v
            prefs.edit().putString("widget", v.toJson()).apply()
        }

    private val _wakePc = MutableStateFlow(prefs.getBoolean("wake_pc", false))
    val wakePc: StateFlow<Boolean> = _wakePc.asStateFlow()

    private val _cellularTailscale = MutableStateFlow(prefs.getBoolean("cellular_tailscale", false))
    val cellularTailscale: StateFlow<Boolean> = _cellularTailscale.asStateFlow()

    private val _pushEnabled = MutableStateFlow(prefs.getBoolean("push_enabled", false))
    val pushEnabled: StateFlow<Boolean> = _pushEnabled.asStateFlow()

    private val _pushDistributor = MutableStateFlow(prefs.getString("push_distributor", null))
    val pushDistributor: StateFlow<String?> = _pushDistributor.asStateFlow()

    private val _pushEndpoint = MutableStateFlow(prefs.getString("push_endpoint", null))
    val pushEndpoint: StateFlow<String?> = _pushEndpoint.asStateFlow()

    private val _vapidPublicKey = MutableStateFlow(prefs.getString("vapid_public_key", null))
    val vapidPublicKey: StateFlow<String?> = _vapidPublicKey.asStateFlow()

    private val _wish = MutableStateFlow(Wish.fromWire(prefs.getString("wish_style", null), prefs.getString("wish_size", null)))

    /** The style and size last chosen for Auto-upscale. */
    val wish: StateFlow<Wish> = _wish.asStateFlow()

    private val _features = MutableStateFlow(prefs.getStringSet("features", emptySet()).orEmpty().toSet())

    /** What the paired PC's version can do. Empty until it was reached once. */
    val features: StateFlow<Set<String>> = _features.asStateFlow()

    private val _presets = MutableStateFlow(decodePresetsJson(prefs.getString("cached_presets", null)))

    /** Offline-cached named presets fetched from `GET /api/v1/presets`. */
    val presets: StateFlow<List<PresetSummary>> = _presets.asStateFlow()

    private val _selectedPresetId = MutableStateFlow(prefs.getString("selected_preset_id", null))
    val selectedPresetId: StateFlow<String?> = _selectedPresetId.asStateFlow()

    private val _wakeTarget = MutableStateFlow(
        run {
            val mac = prefs.getString("wake_mac", null)?.takeIf { it.isNotBlank() && it != "null" }
            val broadcast = prefs.getString("wake_broadcast", null)?.takeIf { it.isNotBlank() && it != "null" }
            val status = prefs.getString("wake_status", null)?.takeIf { it.isNotBlank() && it != "null" }
            val hint = prefs.getString("wake_hint", null)?.takeIf { it.isNotBlank() && it != "null" }
            if (mac != null || status != null || hint != null) {
                WakeTarget(mac = mac, broadcast = broadcast, status = status, hint = hint)
            } else {
                null
            }
        }
    )
    val wakeTarget: StateFlow<WakeTarget?> = _wakeTarget.asStateFlow()

    /** Whether notifications were asked for: once is enough. */
    var askedNotifications: Boolean
        get() = prefs.getBoolean("asked_notifications", false)
        set(v) = prefs.edit().putBoolean("asked_notifications", v).apply()

    var pushToken: String
        get() = prefs.getString("push_token", null)
            ?: UUID.randomUUID().toString().also { prefs.edit().putString("push_token", it).apply() }
        set(v) = prefs.edit().putString("push_token", v).apply()

    var pushPrivateKeyB64: String?
        get() = prefs.getString("push_priv_b64", null)
        set(v) = prefs.edit().putString("push_priv_b64", v).apply()

    var pushPublicKeyB64: String?
        get() = prefs.getString("push_pub_b64", null)
        set(v) = prefs.edit().putString("push_pub_b64", v).apply()

    var pushAuthSecretB64: String?
        get() = prefs.getString("push_auth_b64", null)
        set(v) = prefs.edit().putString("push_auth_b64", v).apply()

    fun setAutoSave(on: Boolean) {
        prefs.edit().putBoolean("auto_save", on).apply()
        _autoSave.value = on
    }

    fun setReceive(on: Boolean) {
        prefs.edit().putBoolean("receive", on).apply()
        _receive.value = on
    }

    fun startBackup(sinceSec: Long) {
        prefs.edit().putBoolean("backup", true).putLong("backup_since", sinceSec).apply()
        _backupSince.value = sinceSec
        _backup.value = true
        setBackupNote(BackupNote())
    }

    fun stopBackup() {
        prefs.edit().putBoolean("backup", false).apply()
        _backup.value = false
    }

    fun setBackupCharging(on: Boolean) {
        prefs.edit().putBoolean("backup_charging", on).apply()
        _backupCharging.value = on
    }

    fun setBackupNote(note: BackupNote) {
        prefs.edit().putString("backup_note", note.toJson()).apply()
        _backupNote.value = note
    }

    fun setWidgetHides(on: Boolean) {
        prefs.edit().putBoolean("widget_hides", on).apply()
        _widgetHides.value = on
    }

    /** Also of what was taken off the list: the PC may not have heard yet that it arrived. */
    fun hasReceived(key: String): Boolean = key in keys("received_keys")

    @Synchronized
    fun addReceived(new: Received) {
        val all = Received.add(_received.value, new)
        prefs.edit()
            .putString("received", Received.encode(all))
            .putString("received_keys", (keys("received_keys") + new.key).takeLast(KEYS_KEPT).joinToString(" "))
            .apply()
        _received.value = all
    }

    /** Takes one off the list, or all of them. The files stay. */
    @Synchronized
    fun forgetReceived(key: String? = null) {
        val left = if (key == null) emptyList() else _received.value.filter { it.key != key }
        prefs.edit().putString("received", Received.encode(left)).apply()
        _received.value = left
    }

    /** True the first time only. */
    @Synchronized
    fun firstProblemWith(key: String): Boolean {
        val known = keys("problem_keys")
        if (key in known) return false
        prefs.edit().putString("problem_keys", (known + key).takeLast(KEYS_KEPT).joinToString(" ")).apply()
        return true
    }

    private fun keys(name: String): List<String> = prefs.getString(name, null).orEmpty().split(' ').filter { it.isNotEmpty() }

    fun setCellularTailscale(on: Boolean) {
        prefs.edit().putBoolean("cellular_tailscale", on).apply()
        _cellularTailscale.value = on
    }

    fun setPushState(enabled: Boolean, distributor: String?, endpoint: String? = _pushEndpoint.value) {
        prefs.edit()
            .putBoolean("push_enabled", enabled)
            .putString("push_distributor", distributor)
            .putString("push_endpoint", endpoint)
            .apply()
        _pushEnabled.value = enabled
        _pushDistributor.value = distributor
        _pushEndpoint.value = endpoint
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

    fun savePresets(list: List<PresetSummary>) {
        prefs.edit().putString("cached_presets", encodePresetsJson(list)).apply()
        _presets.value = list
        val active = _selectedPresetId.value
        if (active != null && list.none { it.id == active }) {
            setSelectedPresetId(null)
        }
    }

    fun setSelectedPresetId(id: String?) {
        val clean = id?.trim()?.takeIf { it.isNotEmpty() }
        prefs.edit().putString("selected_preset_id", clean).apply()
        _selectedPresetId.value = clean
    }

    fun remember(health: PcHealth) {
        // A PC that doesn't know its card's address just now had it before.
        val prevWake = _wakeTarget.value
        val wake = health.wake?.let { w ->
            WakeTarget(
                mac = w.mac ?: prevWake?.mac,
                broadcast = w.broadcast ?: prevWake?.broadcast,
                status = w.status,
                hint = w.hint,
            )
        } ?: prevWake
        val vapid = health.vapidPublicKey ?: _vapidPublicKey.value
        prefs.edit()
            .putStringSet("features", health.features)
            .putString("wake_mac", wake?.mac)
            .putString("wake_broadcast", wake?.broadcast)
            .putString("wake_status", wake?.status)
            .putString("wake_hint", wake?.hint)
            .putString("vapid_public_key", vapid)
            .apply()
        _features.value = health.features
        _wakeTarget.value = wake
        _vapidPublicKey.value = vapid
    }

    /** Another PC was paired. It gets this phone's pictures only if the user says so again. */
    fun forgetPc() {
        stopBackup()
        setBackupNote(BackupNote())
        prefs.edit()
            .remove("features")
            .remove("cached_presets")
            .remove("selected_preset_id")
            .remove("wake_mac")
            .remove("wake_broadcast")
            .remove("wake_status")
            .remove("wake_hint")
            .remove("vapid_public_key")
            .remove("push_endpoint")
            .apply()
        widget = WidgetState()
        _features.value = emptySet()
        _presets.value = emptyList()
        _selectedPresetId.value = null
        _wakeTarget.value = null
        _vapidPublicKey.value = null
        _pushEndpoint.value = null
    }

    companion object {
        const val LIBRARY = "library"
        const val PLAYLIST = "playlist"
        const val FOLLOW = "follow"
        const val RESUME = "resume"

        /** The PC can send things to a phone. */
        const val OUTBOX = "outbox"

        /** The PC takes a copy of the phone's pictures and videos. */
        const val BACKUP = "backup"

        /** Repairs scans of old photos. */
        const val OLD_PHOTOS = "old_photos"

        /** More than the PC keeps waiting. */
        private const val KEYS_KEPT = 300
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

        /** v1.0 capabilities. */
        const val TLS = "tls_spki"
        const val PUSH = "push_wakeup"
        const val TAILSCALE = "tailscale"
        const val PRESETS = "presets"
        const val TRIM = "trim"
        const val FILM = "cubiculum_films"
        const val SAM_MASK = "sam_mask"
        const val CUBICULUM_FILMS = "cubiculum_films"
        const val ULTRAHDR = "ultrahdr"
        const val HEIC_NATIVE = "heic_native"

        fun encodePresetsJson(presets: List<PresetSummary>): String {
            val arr = JSONArray()
            for (p in presets) {
                arr.put(
                    JSONObject()
                        .put("id", p.id)
                        .put("name", p.name)
                        .put("media", p.media)
                        .put("blurb", p.blurb)
                        .put("hdr_compatible", p.hdrCompatible)
                )
            }
            return arr.toString()
        }

        fun decodePresetsJson(raw: String?): List<PresetSummary> {
            if (raw.isNullOrBlank()) return emptyList()
            return runCatching {
                val arr = JSONArray(raw)
                (0 until arr.length()).mapNotNull { i ->
                    val o = arr.optJSONObject(i) ?: return@mapNotNull null
                    val id = o.optString("id", "").ifBlank { o.optString("name", "") }.trim()
                    if (id.isEmpty()) return@mapNotNull null
                    PresetSummary(
                        id = id,
                        name = o.optString("name", id).ifBlank { id },
                        media = o.optString("media", "both").ifBlank { "both" },
                        blurb = o.optString("blurb", ""),
                        hdrCompatible = o.optBoolean("hdr_compatible", false),
                    )
                }
            }.getOrDefault(emptyList())
        }

        fun offersWishes(mode: IngestMode, features: Set<String>) = mode == IngestMode.UPSCALE && WISHES in features

        /** The same as `phone_tag` in library.rs. */
        fun phoneTagOf(id: String): String = MessageDigest.getInstance("SHA-256")
            .digest(id.toByteArray(Charsets.UTF_8)).take(8).joinToString("") { "%02x".format(it) }
    }
}
