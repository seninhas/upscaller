package com.upscaler.companion.work

import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import com.upscaler.companion.UpscalerApp
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeout
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.math.BigInteger
import java.nio.ByteBuffer
import java.security.AlgorithmParameters
import java.security.KeyFactory
import java.security.KeyPairGenerator
import java.security.SecureRandom
import java.security.interfaces.ECPrivateKey
import java.security.interfaces.ECPublicKey
import java.security.spec.ECGenParameterSpec
import java.security.spec.ECParameterSpec
import java.security.spec.ECPoint
import java.security.spec.ECPrivateKeySpec
import java.security.spec.ECPublicKeySpec
import java.security.spec.PKCS8EncodedKeySpec
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.KeyAgreement
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

/**
 * Pure-Kotlin / JCA implementation of RFC 8291 (`aes128gcm` Web Push message encryption/decryption)
 * using P-256 (`secp256r1`) ECDH, HKDF-SHA-256, and AES-128-GCM. Zero third-party crypto dependencies.
 */
object WebPushCrypto {
    data class KeyMaterial(
        val privateKeyPkcs8: ByteArray,
        val publicKeyUncompressed65: ByteArray,
        val authSecret16: ByteArray,
    ) {
        val p256dhBase64Url: String
            get() = Base64.getUrlEncoder().withoutPadding().encodeToString(publicKeyUncompressed65)

        val authBase64Url: String
            get() = Base64.getUrlEncoder().withoutPadding().encodeToString(authSecret16)
    }

    private val WEB_PUSH_INFO_PREFIX = "WebPush: info\u0000".toByteArray(Charsets.US_ASCII)
    private val CEK_INFO = "Content-Encoding: aes128gcm\u0000".toByteArray(Charsets.US_ASCII)
    private val NONCE_INFO = "Content-Encoding: nonce\u0000".toByteArray(Charsets.US_ASCII)

    fun generateKeyMaterial(): KeyMaterial {
        val kpg = KeyPairGenerator.getInstance("EC")
        kpg.initialize(ECGenParameterSpec("secp256r1"), SecureRandom())
        val pair = kpg.generateKeyPair()
        val pub = pair.public as ECPublicKey
        val uncompressed = encodeUncompressedPoint(pub)
        val auth = ByteArray(16).also { SecureRandom().nextBytes(it) }
        return KeyMaterial(
            privateKeyPkcs8 = pair.private.encoded,
            publicKeyUncompressed65 = uncompressed,
            authSecret16 = auth,
        )
    }

    fun decrypt(
        ciphertextBody: ByteArray,
        uaPrivateKeyPkcs8: ByteArray,
        uaPublicUncompressed65: ByteArray,
        authSecret16: ByteArray,
    ): ByteArray {
        val privateKey = KeyFactory.getInstance("EC")
            .generatePrivate(PKCS8EncodedKeySpec(uaPrivateKeyPkcs8)) as ECPrivateKey
        return decryptWithPrivateKey(ciphertextBody, privateKey, uaPublicUncompressed65, authSecret16)
    }

    /** Overload accepting a raw 32-byte P-256 private scalar (useful for RFC 8291 test vectors). */
    fun decryptWithRawPrivateScalar(
        ciphertextBody: ByteArray,
        uaPrivateScalar32: ByteArray,
        uaPublicUncompressed65: ByteArray,
        authSecret16: ByteArray,
    ): ByteArray {
        val params = p256Params()
        val privSpec = ECPrivateKeySpec(BigInteger(1, uaPrivateScalar32), params)
        val privateKey = KeyFactory.getInstance("EC").generatePrivate(privSpec) as ECPrivateKey
        return decryptWithPrivateKey(ciphertextBody, privateKey, uaPublicUncompressed65, authSecret16)
    }

    private fun decryptWithPrivateKey(
        body: ByteArray,
        uaPrivateKey: ECPrivateKey,
        uaPublic65: ByteArray,
        authSecret16: ByteArray,
    ): ByteArray {
        require(uaPublic65.size == 65 && uaPublic65[0] == 0x04.toByte()) { "Invalid uncompressed P-256 UA public key" }
        require(authSecret16.size == 16) { "Invalid 16-byte WebPush auth secret" }
        require(body.size >= 21) { "Truncated aes128gcm header" }

        val salt = body.copyOfRange(0, 16)
        val rsLong = ByteBuffer.wrap(body, 16, 4).int.toLong() and 0xFFFF_FFFFL
        require(rsLong >= 18L) { "Invalid aes128gcm record size: $rsLong" }
        val idLen = body[20].toInt() and 0xFF
        require(idLen == 65) { "Expected 65-byte uncompressed P-256 keyid, got $idLen" }
        val payloadOffset = 21 + idLen
        require(body.size > payloadOffset + 16) { "Truncated aes128gcm payload" }
        val asPublic65 = body.copyOfRange(21, payloadOffset)
        val asPublicKey = decodeUncompressedPoint(asPublic65)

        // RFC 8291 Section 3.3: ecdh_secret -> PRK_key -> IKM
        val ka = KeyAgreement.getInstance("ECDH")
        ka.init(uaPrivateKey)
        ka.doPhase(asPublicKey, true)
        val ecdhSecret = ka.generateSecret()

        val prkKey = hkdfExtract(salt = authSecret16, ikm = ecdhSecret)
        val keyInfo = ByteArray(WEB_PUSH_INFO_PREFIX.size + 65 + 65)
        System.arraycopy(WEB_PUSH_INFO_PREFIX, 0, keyInfo, 0, WEB_PUSH_INFO_PREFIX.size)
        System.arraycopy(uaPublic65, 0, keyInfo, WEB_PUSH_INFO_PREFIX.size, 65)
        System.arraycopy(asPublic65, 0, keyInfo, WEB_PUSH_INFO_PREFIX.size + 65, 65)
        val ikm = hkdfExpand(prk = prkKey, info = keyInfo, length = 32)

        // RFC 8291 Section 3.4: PRK -> CEK (16B) and NONCE (12B)
        val prk = hkdfExtract(salt = salt, ikm = ikm)
        val cek = hkdfExpand(prk = prk, info = CEK_INFO, length = 16)
        val baseNonce = hkdfExpand(prk = prk, info = NONCE_INFO, length = 12)

        val out = ByteArrayOutputStream()
        val keySpec = SecretKeySpec(cek, "AES")
        val rs = rsLong.coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
        var pos = payloadOffset
        var seq = 0L
        while (pos < body.size) {
            val end = minOf(body.size, pos + rs)
            val isFinal = end >= body.size
            val recordCipher = body.copyOfRange(pos, end)
            val recordNonce = xorNonce(baseNonce, seq)
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, keySpec, GCMParameterSpec(128, recordNonce))
            val plain = cipher.doFinal(recordCipher)

            // RFC 8188 Section 2: strip trailing 0x00 padding, then verify delimiter byte (0x02 final, 0x01 intermediate).
            var idx = plain.size - 1
            while (idx >= 0 && plain[idx] == 0x00.toByte()) idx--
            require(idx >= 0) { "Missing RFC 8188 record delimiter" }
            val expectedDelim = if (isFinal) 0x02.toByte() else 0x01.toByte()
            require(plain[idx] == expectedDelim) { "Invalid RFC 8188 record delimiter: ${plain[idx]}" }
            out.write(plain, 0, idx)
            pos = end
            seq++
        }
        return out.toByteArray()
    }

    internal fun hkdfExtract(salt: ByteArray, ikm: ByteArray): ByteArray {
        val actualSalt = if (salt.isEmpty()) ByteArray(32) else salt
        val mac = Mac.getInstance("HmacSHA256")
        mac.init(SecretKeySpec(actualSalt, "HmacSHA256"))
        return mac.doFinal(ikm)
    }

    internal fun hkdfExpand(prk: ByteArray, info: ByteArray, length: Int): ByteArray {
        val out = ByteArray(length)
        var t = ByteArray(0)
        var offset = 0
        var counter = 1
        while (offset < length) {
            val mac = Mac.getInstance("HmacSHA256")
            mac.init(SecretKeySpec(prk, "HmacSHA256"))
            mac.update(t)
            mac.update(info)
            mac.update(counter.toByte())
            t = mac.doFinal()
            val take = minOf(t.size, length - offset)
            System.arraycopy(t, 0, out, offset, take)
            offset += take
            counter++
        }
        return out
    }

    private fun xorNonce(base: ByteArray, seq: Long): ByteArray {
        val out = base.copyOf()
        for (i in 0 until 8) {
            val shift = (7 - i) * 8
            out[4 + i] = (out[4 + i].toInt() xor ((seq ushr shift).toInt() and 0xFF)).toByte()
        }
        return out
    }

    private fun p256Params(): ECParameterSpec = AlgorithmParameters.getInstance("EC").apply {
        init(ECGenParameterSpec("secp256r1"))
    }.getParameterSpec(ECParameterSpec::class.java)

    private fun encodeUncompressedPoint(pub: ECPublicKey): ByteArray {
        val out = ByteArray(65)
        out[0] = 0x04
        val x = bigIntToFixed32(pub.w.affineX)
        val y = bigIntToFixed32(pub.w.affineY)
        System.arraycopy(x, 0, out, 1, 32)
        System.arraycopy(y, 0, out, 33, 32)
        return out
    }

    private fun decodeUncompressedPoint(bytes: ByteArray): ECPublicKey {
        require(bytes.size == 65 && bytes[0] == 0x04.toByte()) { "Invalid uncompressed P-256 point" }
        val x = BigInteger(1, bytes.copyOfRange(1, 33))
        val y = BigInteger(1, bytes.copyOfRange(33, 65))
        val spec = ECPublicKeySpec(ECPoint(x, y), p256Params())
        return KeyFactory.getInstance("EC").generatePublic(spec) as ECPublicKey
    }

    private fun bigIntToFixed32(v: BigInteger): ByteArray {
        val raw = v.toByteArray()
        val out = ByteArray(32)
        if (raw.size >= 32) {
            System.arraycopy(raw, raw.size - 32, out, 0, 32)
        } else {
            System.arraycopy(raw, 0, out, 32 - raw.size, raw.size)
        }
        return out
    }
}

/** Zero-GMS UnifiedPush distributor discovery and registration helper. */
object UnifiedPushClient {
    const val ACTION_REGISTER = "org.unifiedpush.android.distributor.REGISTER"
    const val ACTION_UNREGISTER = "org.unifiedpush.android.distributor.UNREGISTER"
    const val ACTION_MESSAGE_ACK = "org.unifiedpush.android.distributor.MESSAGE_ACK"

    const val ACTION_NEW_ENDPOINT = "org.unifiedpush.android.connector.NEW_ENDPOINT"
    const val ACTION_MESSAGE = "org.unifiedpush.android.connector.MESSAGE"
    const val ACTION_UNREGISTERED = "org.unifiedpush.android.connector.UNREGISTERED"
    const val ACTION_REGISTRATION_FAILED = "org.unifiedpush.android.connector.REGISTRATION_FAILED"
    const val ACTION_REGISTRATION_REFUSED = "org.unifiedpush.android.connector.REGISTRATION_REFUSED"

    /** Returns package names of all installed UnifiedPush distributors on this device. */
    fun findDistributors(context: Context): List<String> {
        val pm = context.packageManager
        val intent = Intent(ACTION_REGISTER)
        val receivers = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            pm.queryBroadcastReceivers(intent, PackageManager.ResolveInfoFlags.of(0))
        } else {
            @Suppress("DEPRECATION")
            pm.queryBroadcastReceivers(intent, 0)
        }
        return receivers.mapNotNull { it.activityInfo?.packageName }.distinct().sorted()
    }

    fun ensureKeys(app: UpscalerApp): WebPushCrypto.KeyMaterial {
        val prefs = app.prefs
        val priv = prefs.pushPrivateKeyB64
        val pub = prefs.pushPublicKeyB64
        val auth = prefs.pushAuthSecretB64
        if (!priv.isNullOrBlank() && !pub.isNullOrBlank() && !auth.isNullOrBlank()) {
            val dec = Base64.getUrlDecoder()
            val km = runCatching {
                WebPushCrypto.KeyMaterial(dec.decode(priv), dec.decode(pub), dec.decode(auth))
            }.getOrNull()
            if (km != null && km.publicKeyUncompressed65.size == 65 && km.authSecret16.size == 16) return km
        }
        val fresh = WebPushCrypto.generateKeyMaterial()
        val enc = Base64.getUrlEncoder().withoutPadding()
        prefs.pushPrivateKeyB64 = enc.encodeToString(fresh.privateKeyPkcs8)
        prefs.pushPublicKeyB64 = enc.encodeToString(fresh.publicKeyUncompressed65)
        prefs.pushAuthSecretB64 = enc.encodeToString(fresh.authSecret16)
        return fresh
    }

    fun register(app: UpscalerApp, distributorPackage: String) {
        ensureKeys(app)
        val token = app.prefs.pushToken
        app.prefs.setPushState(enabled = true, distributor = distributorPackage)
        val pi = PendingIntent.getBroadcast(
            app,
            "up_reg".hashCode(),
            Intent(app, PushReceiver::class.java),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val intent = Intent(ACTION_REGISTER).apply {
            `package` = distributorPackage
            putExtra("token", token)
            putExtra("application", app.packageName)
            putExtra("pi", pi)
            app.prefs.vapidPublicKey.value?.takeIf { it.isNotBlank() }?.let { putExtra("vapid", it) }
            putExtra("message", "Instant Officina job completion alerts")
        }
        app.sendBroadcast(intent)
        app.diag.add("UnifiedPush REGISTER sent to $distributorPackage")
    }

    fun unregister(app: UpscalerApp) {
        val dist = app.prefs.pushDistributor.value
        val token = app.prefs.pushToken
        app.prefs.setPushState(enabled = false, distributor = null, endpoint = null)
        if (!dist.isNullOrBlank()) {
            val intent = Intent(ACTION_UNREGISTER).apply {
                `package` = dist
                putExtra("token", token)
            }
            app.sendBroadcast(intent)
            app.diag.add("UnifiedPush UNREGISTER sent to $dist")
        }
    }

    fun sendAck(app: UpscalerApp, messageId: String) {
        val dist = app.prefs.pushDistributor.value ?: return
        val intent = Intent(ACTION_MESSAGE_ACK).apply {
            `package` = dist
            putExtra("token", app.prefs.pushToken)
            putExtra("id", messageId)
        }
        app.sendBroadcast(intent)
    }
}

/**
 * UnifiedPush connector BroadcastReceiver handling `NEW_ENDPOINT`, `MESSAGE`, `UNREGISTERED`,
 * and registration errors with pure-Kotlin RFC 8291 `aes128gcm` decryption.
 */
class PushReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val app = context.applicationContext as UpscalerApp
        val action = intent.action ?: return
        val token = intent.getStringExtra("token")
        if (token != null && token != app.prefs.pushToken) return

        val pending = goAsync()
        scope.launch {
            try {
                withTimeout(8_000L) {
                    when (action) {
                        UnifiedPushClient.ACTION_NEW_ENDPOINT -> handleNewEndpoint(app, intent)
                        UnifiedPushClient.ACTION_MESSAGE -> handleMessage(app, intent)
                        UnifiedPushClient.ACTION_UNREGISTERED -> handleUnregistered(app)
                        UnifiedPushClient.ACTION_REGISTRATION_FAILED,
                        UnifiedPushClient.ACTION_REGISTRATION_REFUSED -> {
                            val reason = intent.getStringExtra("message").orEmpty()
                            app.diag.add("UnifiedPush registration rejected: $action $reason")
                            app.prefs.setPushState(enabled = false, distributor = null, endpoint = null)
                        }
                    }
                }
            } catch (e: Exception) {
                app.diag.add("UnifiedPush handler error: ${e.javaClass.simpleName} ${e.message.orEmpty()}")
            } finally {
                pending.finish()
            }
        }
    }

    private suspend fun handleNewEndpoint(app: UpscalerApp, intent: Intent) {
        val endpoint = intent.getStringExtra("endpoint")?.trim()?.takeIf { it.isNotEmpty() } ?: return
        val dist = app.prefs.pushDistributor.value
        app.prefs.setPushState(enabled = true, distributor = dist, endpoint = endpoint)
        val keys = UnifiedPushClient.ensureKeys(app)
        val cfg = app.vault.current()
        if (cfg.isPaired) {
            runCatching {
                app.api.registerPush(cfg, endpoint, keys.p256dhBase64Url, keys.authBase64Url)
                app.diag.add("UnifiedPush endpoint registered with Officina")
            }.onFailure {
                app.diag.add("UnifiedPush PC register failed: ${it.message.orEmpty()}")
            }
        }
    }

    private suspend fun handleMessage(app: UpscalerApp, intent: Intent) {
        intent.getStringExtra("id")?.takeIf { it.isNotBlank() }?.let { id ->
            UnifiedPushClient.sendAck(app, id)
        }
        // What came is not always readable, and then it may be this.
        var forThisPhone = true
        val rawBytes = intent.getByteArrayExtra("bytesMessage")
            ?: intent.getStringExtra("message")?.toByteArray(Charsets.UTF_8)
        if (rawBytes != null && rawBytes.isNotEmpty()) {
            val keys = UnifiedPushClient.ensureKeys(app)
            val decrypted = runCatching {
                WebPushCrypto.decrypt(
                    ciphertextBody = rawBytes,
                    uaPrivateKeyPkcs8 = keys.privateKeyPkcs8,
                    uaPublicUncompressed65 = keys.publicKeyUncompressed65,
                    authSecret16 = keys.authSecret16,
                )
            }.getOrNull()
            if (decrypted != null) {
                app.diag.add("UnifiedPush decrypted (${decrypted.size} B)")
                forThisPhone = runCatching { JSONObject(String(decrypted)).optString("event") == "outbox" }.getOrDefault(true)
            }
        }
        if (forThisPhone) {
            PostWorker.enqueue(app)
            withTimeoutOrNull(4_000) { PostWorker.fetchSmall(app) }
        }
        // Trigger immediate FollowWorker check (and raise brief shortService if needed).
        val checked = runCatching { FollowWorker.checkOnceNow(app) }.getOrDefault(false)
        if (!checked) {
            RaiseToForegroundService.trigger(app)
        }
    }

    private suspend fun handleUnregistered(app: UpscalerApp) {
        app.prefs.setPushState(enabled = false, distributor = null, endpoint = null)
        val cfg = app.vault.current()
        if (cfg.isPaired) {
            runCatching { app.api.unregisterPush(cfg) }
        }
        app.diag.add("UnifiedPush unregistered")
    }

    companion object {
        private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    }
}
