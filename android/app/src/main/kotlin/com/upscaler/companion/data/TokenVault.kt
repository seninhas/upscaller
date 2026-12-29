package com.upscaler.companion.data

import android.content.Context
import android.content.SharedPreferences
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Persists companion server settings (v2 schema: `lanHost`, optional `tailscaleHost`, optional
 * `spkiSha256` TLS pin) with the Bearer token encrypted using an Android Keystore AES-256-GCM key.
 *
 * Keeps `PREFS_NAME`, `KEY_ALIAS`, and `KEY_HOST` unchanged so existing v1 installs migrate
 * seamlessly in-place with zero re-pairing.
 */
class TokenVault internal constructor(
    private val prefs: SharedPreferences,
    private val encryptToken: (String) -> String,
    private val decryptToken: (String) -> String?,
) {
    constructor(context: Context) : this(
        prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE),
        encryptToken = ::keystoreEncrypt,
        decryptToken = ::keystoreDecrypt,
    )

    private val _config = MutableStateFlow(loadInternal())
    val config: StateFlow<ServerConfig> = _config.asStateFlow()

    fun current(): ServerConfig = _config.value

    fun save(cfg: ServerConfig) {
        val cleanLan = cfg.lanHost.trim()
        val cleanTs = cfg.tailscaleHost?.trim()?.takeIf { it.isNotEmpty() }
        val cleanSpki = cfg.spkiSha256?.trim()?.takeIf { it.isNotEmpty() }
        val cleanName = cfg.pcName.trim().ifEmpty { "Officina PC" }
        val normalized = cfg.copy(
            lanHost = cleanLan,
            tailscaleHost = cleanTs,
            spkiSha256 = cleanSpki,
            pcName = cleanName,
        )
        val encrypted = if (normalized.token.isNotEmpty()) encryptToken(normalized.token) else ""
        prefs.edit()
            .putInt(KEY_SCHEMA_VERSION, SCHEMA_VERSION)
            .putString(KEY_HOST, normalized.lanHost)
            .putString(KEY_TAILSCALE_HOST, normalized.tailscaleHost)
            .putString(KEY_SPKI_SHA256, normalized.spkiSha256)
            .putInt(KEY_PORT, normalized.port)
            .putString(KEY_PC_NAME, normalized.pcName)
            .putString(KEY_DEFAULT_MODE, normalized.defaultMode.wire)
            .putString(KEY_TOKEN_ENC, encrypted)
            .apply()
        _config.value = normalized
    }

    fun updateHost(host: String, port: Int? = null) {
        val cur = _config.value
        val next = cur.copy(lanHost = host.trim(), port = port ?: cur.port)
        if (next != cur) save(next)
    }

    fun updateTailscaleHost(tailscaleHost: String?) {
        val cur = _config.value
        val clean = tailscaleHost?.trim()?.takeIf { it.isNotEmpty() && LanGuard.isPrivateLanHost(it) }
        val next = cur.copy(tailscaleHost = clean)
        if (next != cur) save(next)
    }

    fun updateSpkiPin(spkiSha256: String?) {
        val cur = _config.value
        val clean = spkiSha256?.trim()?.takeIf { SpkiPin.isValidBase64Url(it) }
        val next = cur.copy(spkiSha256 = clean)
        if (next != cur) save(next)
    }

    /** Heals LAN and/or Tailscale host addresses reported by `/api/v1/health`. */
    fun updateEndpoints(lan: String?, tailscale: String?) {
        val cur = _config.value
        val nextLan = lan?.trim()?.takeIf { it.isNotEmpty() && LanGuard.isPrivateLanHost(it) } ?: cur.lanHost
        val nextTs = tailscale?.trim()?.takeIf { it.isNotEmpty() && LanGuard.isPrivateLanHost(it) } ?: cur.tailscaleHost
        val next = cur.copy(lanHost = nextLan, tailscaleHost = nextTs)
        if (next != cur) save(next)
    }

    fun updateDefaultMode(mode: IngestMode) {
        save(_config.value.copy(defaultMode = mode))
    }

    fun clearPairing() {
        save(ServerConfig(defaultMode = _config.value.defaultMode))
    }

    private fun loadInternal(): ServerConfig {
        val schema = prefs.getInt(KEY_SCHEMA_VERSION, 1)
        val lanHost = prefs.getString(KEY_HOST, "").orEmpty().trim()
        val tailscaleHost = prefs.getString(KEY_TAILSCALE_HOST, null)?.trim()?.takeIf { it.isNotEmpty() }
        val spkiSha256 = prefs.getString(KEY_SPKI_SHA256, null)?.trim()?.takeIf { SpkiPin.isValidBase64Url(it) }
        val port = prefs.getInt(KEY_PORT, 7865)
        val pcName = prefs.getString(KEY_PC_NAME, "Officina PC").orEmpty().ifBlank { "Officina PC" }
        val mode = IngestMode.fromWire(prefs.getString(KEY_DEFAULT_MODE, null))
        val enc = prefs.getString(KEY_TOKEN_ENC, "").orEmpty()
        val token = if (enc.isNotEmpty()) decryptToken(enc).orEmpty() else ""

        // Seamless in-place v1 -> v2 schema migration preserving all v1 credentials.
        if (schema < SCHEMA_VERSION) {
            prefs.edit().putInt(KEY_SCHEMA_VERSION, SCHEMA_VERSION).apply()
        }

        return ServerConfig(
            lanHost = lanHost,
            port = port,
            token = token,
            pcName = pcName,
            defaultMode = mode,
            tailscaleHost = tailscaleHost,
            spkiSha256 = spkiSha256,
        )
    }

    companion object {
        internal const val PREFS_NAME = "upscaler_companion_prefs"
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val KEY_ALIAS = "upscaler_companion_token_key"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"

        internal const val SCHEMA_VERSION = 2
        internal const val KEY_SCHEMA_VERSION = "schema_version"
        internal const val KEY_HOST = "host"
        internal const val KEY_TAILSCALE_HOST = "tailscale_host"
        internal const val KEY_SPKI_SHA256 = "spki_sha256"
        internal const val KEY_PORT = "port"
        internal const val KEY_PC_NAME = "pc_name"
        internal const val KEY_DEFAULT_MODE = "default_mode"
        internal const val KEY_TOKEN_ENC = "token_enc"

        private fun secretKey(): SecretKey {
            val ks = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
            val existing = ks.getEntry(KEY_ALIAS, null) as? KeyStore.SecretKeyEntry
            if (existing != null) return existing.secretKey
            val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
            gen.init(
                KeyGenParameterSpec.Builder(
                    KEY_ALIAS,
                    KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
                )
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256)
                    .build()
            )
            return gen.generateKey()
        }

        private fun keystoreEncrypt(plain: String): String {
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.ENCRYPT_MODE, secretKey())
            val iv = cipher.iv
            val ciphertext = cipher.doFinal(plain.toByteArray(Charsets.UTF_8))
            val combined = ByteArray(1 + iv.size + ciphertext.size)
            combined[0] = iv.size.toByte()
            System.arraycopy(iv, 0, combined, 1, iv.size)
            System.arraycopy(ciphertext, 0, combined, 1 + iv.size, ciphertext.size)
            return Base64.encodeToString(combined, Base64.NO_WRAP)
        }

        private fun keystoreDecrypt(encoded: String): String? = runCatching {
            val combined = Base64.decode(encoded, Base64.NO_WRAP)
            if (combined.size < 14) return null
            val ivLen = combined[0].toInt() and 0xFF
            if (combined.size <= 1 + ivLen) return null
            val iv = combined.copyOfRange(1, 1 + ivLen)
            val ciphertext = combined.copyOfRange(1 + ivLen, combined.size)
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, secretKey(), GCMParameterSpec(128, iv))
            String(cipher.doFinal(ciphertext), Charsets.UTF_8)
        }.getOrNull()
    }
}
