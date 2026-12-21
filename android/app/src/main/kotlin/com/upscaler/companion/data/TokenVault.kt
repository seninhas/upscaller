package com.upscaler.companion.data

import android.content.Context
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
 * Persists companion server settings with the Bearer token encrypted using an
 * Android Keystore AES-256-GCM key (hardware-backed when available).
 */
class TokenVault(context: Context) {
    private val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    private val _config = MutableStateFlow(loadInternal())
    val config: StateFlow<ServerConfig> = _config.asStateFlow()

    fun current(): ServerConfig = _config.value

    fun save(cfg: ServerConfig) {
        val encrypted = if (cfg.token.isNotEmpty()) encrypt(cfg.token) else ""
        prefs.edit()
            .putString(KEY_HOST, cfg.host.trim())
            .putInt(KEY_PORT, cfg.port)
            .putString(KEY_PC_NAME, cfg.pcName.trim().ifEmpty { "Upscaler PC" })
            .putString(KEY_DEFAULT_MODE, cfg.defaultMode.wire)
            .putString(KEY_TOKEN_ENC, encrypted)
            .apply()
        _config.value = cfg
    }

    fun updateHost(host: String, port: Int? = null) {
        val cur = _config.value
        val next = cur.copy(host = host.trim(), port = port ?: cur.port)
        if (next != cur) save(next)
    }

    fun updateDefaultMode(mode: IngestMode) {
        save(_config.value.copy(defaultMode = mode))
    }

    fun clearPairing() {
        save(ServerConfig(defaultMode = _config.value.defaultMode))
    }

    private fun loadInternal(): ServerConfig {
        val host = prefs.getString(KEY_HOST, "").orEmpty()
        val port = prefs.getInt(KEY_PORT, 7865)
        val pcName = prefs.getString(KEY_PC_NAME, "Upscaler PC").orEmpty()
        val mode = IngestMode.fromWire(prefs.getString(KEY_DEFAULT_MODE, null))
        val enc = prefs.getString(KEY_TOKEN_ENC, "").orEmpty()
        val token = if (enc.isNotEmpty()) decrypt(enc).orEmpty() else ""
        return ServerConfig(host = host, port = port, token = token, pcName = pcName, defaultMode = mode)
    }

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

    private fun encrypt(plain: String): String {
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

    private fun decrypt(encoded: String): String? = runCatching {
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

    companion object {
        private const val PREFS_NAME = "upscaler_companion_prefs"
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val KEY_ALIAS = "upscaler_companion_token_key"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val KEY_HOST = "host"
        private const val KEY_PORT = "port"
        private const val KEY_PC_NAME = "pc_name"
        private const val KEY_DEFAULT_MODE = "default_mode"
        private const val KEY_TOKEN_ENC = "token_enc"
    }
}
