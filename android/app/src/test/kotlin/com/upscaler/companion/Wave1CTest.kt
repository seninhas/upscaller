package com.upscaler.companion

import android.content.SharedPreferences
import androidx.room.migration.Migration
import androidx.sqlite.db.SupportSQLiteDatabase
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.EndpointRouter
import com.upscaler.companion.data.IdentityProof
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.PairingUri
import com.upscaler.companion.data.PcWaker
import com.upscaler.companion.data.PendingIngestDb
import com.upscaler.companion.data.PendingIngestEntity
import com.upscaler.companion.data.PinnedSpkiTrustManager
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.SpkiPin
import com.upscaler.companion.data.TokenVault
import com.upscaler.companion.work.TransferCoordinator
import com.upscaler.companion.work.WebPushCrypto
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import java.lang.reflect.Proxy
import java.math.BigInteger
import java.security.KeyPairGenerator
import java.security.Principal
import java.security.PublicKey
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import java.sql.Connection
import java.sql.DriverManager
import java.util.Base64
import java.util.Date
import java.util.concurrent.atomic.AtomicLong
import javax.crypto.Mac
import javax.crypto.spec.SecretKeySpec

class Wave1CTest {

    private val sampleSpki = SpkiPin.encodeBase64Url(ByteArray(32) { (it * 7 + 3).toByte() })

    @Test
    fun pairingUriV2ParsesBothSchemesWithTailscaleAndSpkiAndRejectsInvalid() {
        val u1 = PairingUri.parse(
            "upscaler://pair?v=2&name=Officina%20Studio&host=192.168.1.50&port=7865" +
                "&token=0123456789abcdef0123456789abcdef&ts=100.88.12.34&spki=$sampleSpki"
        )
        assertNotNull(u1)
        assertEquals(2, u1!!.version)
        assertEquals("Officina Studio", u1.name)
        assertEquals("192.168.1.50", u1.host)
        assertEquals("100.88.12.34", u1.tailscaleHost)
        assertEquals(sampleSpki, u1.spkiSha256)

        val u2 = PairingUri.parse(
            "nuntius://pair?v=2&name=Rig&host=10.0.0.12&port=7865" +
                "&token=0123456789abcdef0123456789abcdef&ts=100.64.0.1&spki=$sampleSpki"
        )
        assertNotNull(u2)
        assertEquals("100.64.0.1", u2!!.tailscaleHost)
        assertEquals(sampleSpki, u2.spkiSha256)

        // Tailscale CGNAT (100.64.0.0/10) allowed; outside range rejected.
        assertTrue(LanGuard.isPrivateLanHost("100.64.0.1"))
        assertTrue(LanGuard.isPrivateLanHost("100.127.255.254"))
        assertFalse(LanGuard.isPrivateLanHost("100.63.255.254"))
        assertFalse(LanGuard.isPrivateLanHost("100.128.0.1"))

        // Reject public Tailscale IP.
        assertNull(
            PairingUri.parse(
                "nuntius://pair?v=2&host=192.168.1.50&port=7865&token=0123456789abcdef0123456789abcdef&ts=8.8.8.8&spki=$sampleSpki"
            )
        )
        // Reject malformed SPKI pin (wrong length).
        assertNull(
            PairingUri.parse(
                "nuntius://pair?v=2&host=192.168.1.50&port=7865&token=0123456789abcdef0123456789abcdef&spki=short"
            )
        )
    }

    @Test
    fun tokenVaultMigratesV1ToV2InPlaceWithZeroRePair() {
        val store = InMemorySharedPrefs()
        store.edit()
            .putString(TokenVault.KEY_HOST, "192.168.1.44")
            .putInt(TokenVault.KEY_PORT, 7865)
            .putString(TokenVault.KEY_PC_NAME, "Workshop PC")
            .putString(TokenVault.KEY_DEFAULT_MODE, IngestMode.UPSCALE.wire)
            .putString(TokenVault.KEY_TOKEN_ENC, "enc:0123456789abcdef0123456789abcdef")
            .apply()

        val vault = TokenVault(
            prefs = store,
            encryptToken = { "enc:$it" },
            decryptToken = { it.removePrefix("enc:") },
        )

        val migrated = vault.current()
        assertTrue(migrated.isPaired)
        assertEquals("192.168.1.44", migrated.lanHost)
        assertEquals("192.168.1.44", migrated.host)
        assertEquals(7865, migrated.port)
        assertEquals("Workshop PC", migrated.pcName)
        assertEquals(IngestMode.UPSCALE, migrated.defaultMode)
        assertEquals("0123456789abcdef0123456789abcdef", migrated.token)
        assertNull(migrated.tailscaleHost)
        assertNull(migrated.spkiSha256)
        assertEquals(TokenVault.SCHEMA_VERSION, store.getInt(TokenVault.KEY_SCHEMA_VERSION, 1))

        // Persist v2 fields (Tailscale + SPKI pin) and reload cleanly.
        vault.updateEndpoints("192.168.1.88", "100.90.10.2")
        vault.updateSpkiPin(sampleSpki)
        val reloaded = TokenVault(
            prefs = store,
            encryptToken = { "enc:$it" },
            decryptToken = { it.removePrefix("enc:") },
        ).current()
        assertEquals("192.168.1.88", reloaded.lanHost)
        assertEquals("100.90.10.2", reloaded.tailscaleHost)
        assertEquals(sampleSpki, reloaded.spkiSha256)
        assertTrue(reloaded.usesTls)
        assertEquals("https://192.168.1.88:7865", reloaded.baseUrl)
    }

    @Test
    fun proofV2MatchesHmacSha256Specification() {
        val token = "0123456789abcdef0123456789abcdef"
        val nonce = "00112233445566778899aabbccddeeff"
        val expected = Mac.getInstance("HmacSHA256").run {
            init(SecretKeySpec(token.toByteArray(Charsets.UTF_8), "HmacSHA256"))
            doFinal("upscaler-pc-v2:$nonce:$sampleSpki".toByteArray(Charsets.UTF_8))
                .joinToString("") { "%02x".format(it) }
        }
        assertEquals(expected, IdentityProof.ofV2(token, nonce, sampleSpki))
    }

    @Test
    fun pinnedSpkiTrustManagerAcceptsMatchingLeafAndRejectsMismatch() {
        val kpg = KeyPairGenerator.getInstance("EC").apply { initialize(256) }
        val goodCert = fakeCert(kpg.generateKeyPair().public)
        val badCert = fakeCert(kpg.generateKeyPair().public)

        val expectedHash = SpkiPin.sha256Of(goodCert)
        val tm = PinnedSpkiTrustManager(expectedHash)

        // Standard 2-arg and reflective 3-arg Android X509TrustManagerExtensions overload accept match.
        tm.checkServerTrusted(arrayOf(goodCert), "ECDHE_ECDSA")
        val verifiedChain = tm.checkServerTrusted(arrayOf(goodCert), "ECDHE_ECDSA", "192.168.1.50")
        assertEquals(1, verifiedChain.size)

        // Mismatched certificate must throw CertificateException.
        try {
            tm.checkServerTrusted(arrayOf(badCert), "ECDHE_ECDSA")
            fail("Expected CertificateException for mismatched SPKI")
        } catch (_: CertificateException) {
            // Expected
        }
        try {
            tm.checkServerTrusted(arrayOf(badCert), "ECDHE_ECDSA", "192.168.1.50")
            fail("Expected CertificateException for mismatched SPKI on 3-arg overload")
        } catch (_: CertificateException) {
            // Expected
        }
        try {
            tm.checkServerTrusted(emptyArray(), "ECDHE_ECDSA")
            fail("Expected CertificateException for empty chain")
        } catch (_: CertificateException) {
            // Expected
        }
    }

    @Test
    fun endpointRouterHappyEyeballsCachesWinnerAndHealsLanOnTailscaleWin() = runBlocking {
        val clock = AtomicLong(1_000L)
        val healed = mutableListOf<String>()
        val cfg = ServerConfig(
            lanHost = "192.168.1.50",
            port = 7865,
            token = "0123456789abcdef0123456789abcdef",
            tailscaleHost = "100.88.12.34",
            spkiSha256 = sampleSpki,
        )

        // Case 1: LAN answers quickly -> LAN wins before Tailscale stagger.
        var probes = 0
        val lanRouter = EndpointRouter(
            probeHost = { _, host ->
                probes++
                if (host == "192.168.1.50") {
                    EndpointRouter.ProbeResult.Reachable()
                } else {
                    delay(100)
                    EndpointRouter.ProbeResult.Reachable()
                }
            },
            nowMs = { clock.get() },
            staggerDelayMs = 180L,
        )
        assertEquals("192.168.1.50", lanRouter.resolve(cfg))
        assertEquals("192.168.1.50", lanRouter.currentHost(cfg))
        // Cached within 60s -> zero additional probes.
        val countAfterFirst = probes
        clock.addAndGet(30_000L)
        assertEquals("192.168.1.50", lanRouter.resolve(cfg))
        assertEquals(countAfterFirst, probes)

        // Case 2: LAN fails immediately (ENETUNREACH / SPKI mismatch) -> Tailscale wins immediately & heals LAN IP.
        val tsRouter = EndpointRouter(
            probeHost = { _, host ->
                if (host == "192.168.1.50") {
                    EndpointRouter.ProbeResult.ImmediateFailure
                } else {
                    EndpointRouter.ProbeResult.Reachable(reportedLan = "192.168.1.99")
                }
            },
            onLanHealed = { healed += it },
            nowMs = { clock.get() },
            staggerDelayMs = 5_000L, // Would fail/stall if immediate-failure fast-start didn't trigger!
        )
        val startMs = System.currentTimeMillis()
        assertEquals("100.88.12.34", tsRouter.resolve(cfg))
        val elapsed = System.currentTimeMillis() - startMs
        assertTrue("Expected fast Tailscale fallback, took ${elapsed}ms", elapsed < 2_000L)
        assertEquals(listOf("192.168.1.99"), healed)
        assertEquals("https://100.88.12.34:7865", tsRouter.activeBaseUrl(cfg))
        val tsApi = ApiClient(hostResolver = tsRouter::currentHost)
        assertEquals("https://100.88.12.34:7865", tsApi.activeBaseUrl(cfg))
        assertEquals("https://100.88.12.34:7865/api/v1/items/42/thumbnail", tsApi.thumbnailUrl(cfg, 42L))

        // Invalidation clears cache -> falls back to LAN host.
        tsRouter.invalidate()
        assertEquals("192.168.1.50", tsRouter.currentHost(cfg))
        assertEquals("https://192.168.1.50:7865", tsRouter.activeBaseUrl(cfg))
    }

    @Test
    fun roomMigration8To9AddsV10ColumnsOnRealSqlite() {
        DriverManager.getConnection("jdbc:sqlite::memory:").use { db ->
            db.createStatement().use {
                it.execute(
                    "CREATE TABLE pending_ingest (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, kind TEXT NOT NULL, url TEXT, stagedPath TEXT, " +
                        "displayName TEXT NOT NULL, mimeType TEXT, sizeBytes INTEGER NOT NULL, modeWire TEXT NOT NULL, createdAtMs INTEGER NOT NULL, " +
                        "attempts INTEGER NOT NULL, lastError TEXT)"
                )
                it.execute("INSERT INTO pending_ingest VALUES (1, 'media', NULL, '/staged/clip.mp4', 'clip.mp4', 'video/mp4', 4096, 'upscale', 100, 0, NULL)")
            }
            val room = db.asRoom()
            val migrations: List<Migration> = listOf(
                PendingIngestDb.MIGRATION_1_2,
                PendingIngestDb.MIGRATION_2_3,
                PendingIngestDb.MIGRATION_3_4,
                PendingIngestDb.MIGRATION_4_5,
                PendingIngestDb.MIGRATION_5_6,
                PendingIngestDb.MIGRATION_6_7,
                PendingIngestDb.MIGRATION_7_8,
                PendingIngestDb.MIGRATION_8_9,
            )
            assertEquals(8, PendingIngestDb.MIGRATION_8_9.startVersion)
            assertEquals(9, PendingIngestDb.MIGRATION_8_9.endVersion)
            migrations.forEach { it.migrate(room) }

            val columns = db.rows("PRAGMA table_info(pending_ingest)").associateBy { it["name"] }
            val expectedTypes = mapOf(
                "presetId" to "TEXT",
                "trimStartMs" to "INTEGER",
                "trimEndMs" to "INTEGER",
                "sourceWorkId" to "TEXT",
                "filmSpotJson" to "TEXT",
            )
            for ((col, type) in expectedTypes) {
                val info = columns[col]
                assertNotNull("Missing column $col", info)
                assertEquals(listOf(type, 0, null), listOf("type", "notnull", "dflt_value").map { info!![it] })
            }

            val rows = db.rows("SELECT * FROM pending_ingest")
            assertEquals(1, rows.size)
            assertEquals("clip.mp4", rows[0]["displayName"])
            for (col in expectedTypes.keys) assertNull(rows[0][col])

            val entity = PendingIngestEntity(kind = PendingIngestEntity.KIND_MEDIA, displayName = "clip.mp4")
            assertNull(entity.presetId)
            assertNull(entity.trimStartMs)
            assertNull(entity.trimEndMs)
            assertNull(entity.sourceWorkId)
            assertNull(entity.filmSpotJson)
        }
    }

    @Test
    fun webPushCryptoDecryptsOfficialRfc8291Section5TestVector() {
        val dec = Base64.getUrlDecoder()
        val uaPrivateScalar = dec.decode("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94")
        val uaPublic65 = dec.decode("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4")
        val authSecret16 = dec.decode("BTBZMqHH6r4Tts7J_aSIgg")
        val ciphertext = dec.decode(
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        )

        val plaintext = WebPushCrypto.decryptWithRawPrivateScalar(
            ciphertextBody = ciphertext,
            uaPrivateScalar32 = uaPrivateScalar,
            uaPublicUncompressed65 = uaPublic65,
            authSecret16 = authSecret16,
        )
        assertEquals("When I grow up, I want to be a watermelon", String(plaintext, Charsets.UTF_8))
    }

    @Test
    fun healthParsesV10FieldsAndDualPortWolAndTransferLockWork() {
        val health = ApiClient.parseHealth(
            JSONObject(
                """{
                    "app":"Officina",
                    "host_name":"StudioPC",
                    "gpu":"RTX 5070 Ti",
                    "spki":"$sampleSpki",
                    "vapid_public_key":"BEl62iUYgUivxIkv69yViEuiBIa-Ib9-SkvMeAtA3LFgDzkrxZJjSgSnfckjBJuBkr3qBUYIHBQFLXYp5Nksh8U",
                    "endpoints":{"lan":"192.168.1.50","tailscale":"100.88.12.34"},
                    "wake":{"mac":"D8:43:AE:01:02:0F","broadcast":"192.168.1.255","status":"s0ix_warning","hint":"Enable Wake on Magic Packet in BIOS"},
                    "features":["library","tls_spki","push_wakeup","cubiculum_films","tailscale"]
                }"""
            )
        )
        assertEquals(sampleSpki, health.spki)
        assertNotNull(health.vapidPublicKey)
        assertEquals("192.168.1.50", health.endpoints?.lan)
        assertEquals("100.88.12.34", health.endpoints?.tailscale)
        assertEquals("D8:43:AE:01:02:0F", health.wake?.mac)
        assertEquals("192.168.1.255", health.wake?.broadcast)
        assertEquals("s0ix_warning", health.wake?.status)
        assertEquals("Enable Wake on Magic Packet in BIOS", health.wake?.hint)
        assertEquals("tls_spki", AppPrefs.TLS)
        assertEquals("push_wakeup", AppPrefs.PUSH)
        assertEquals("cubiculum_films", AppPrefs.FILM)
        assertTrue(AppPrefs.TLS in health.features && AppPrefs.PUSH in health.features && AppPrefs.FILM in health.features)

        assertArrayEquals(intArrayOf(9, 7), PcWaker.WOL_PORTS)

        assertTrue(TransferCoordinator.tryAcquire("item-lock-1"))
        assertFalse(TransferCoordinator.tryAcquire("item-lock-1"))
        TransferCoordinator.release("item-lock-1")
        assertTrue(TransferCoordinator.tryAcquire("item-lock-1"))
        TransferCoordinator.release("item-lock-1")
    }

    @Test
    fun wakeDiagNullFieldsNeverBecomeLiteralNullStringAnd403IsPrivateLockedNotPairingRefused() {
        val health = ApiClient.parseHealth(
            JSONObject(
                """{
                    "app":"Officina",
                    "host_name":"StudioPC",
                    "gpu":"RTX 5070 Ti",
                    "wake":{"mac":null,"broadcast":null,"status":"s0ix_warning","hint":"WoL unavailable on Wi-Fi"}
                }"""
            )
        )
        assertNotNull(health.wake)
        assertNull(health.wake!!.mac)
        assertNull(health.wake!!.broadcast)
        assertFalse(health.wake!!.canWake)
        assertEquals("s0ix_warning", health.wake!!.status)
        assertEquals("WoL unavailable on Wi-Fi", health.wake!!.hint)

        val err403 = ApiClient.PcException(403, "Private Cubiculum works are locked")
        assertTrue(err403.isPrivateLocked)
        assertFalse(err403.isPairingRefused)
        assertFalse(err403.isFinal)

        val err401 = ApiClient.PcException(401, "Unauthorized")
        assertTrue(err401.isPairingRefused)
        assertFalse(err401.isPrivateLocked)
        assertFalse(err401.isFinal)
    }

    private fun Connection.asRoom() = Proxy.newProxyInstance(javaClass.classLoader, arrayOf(SupportSQLiteDatabase::class.java)) { _, method, args ->
        check(method.name == "execSQL" && args.size == 1) { "${method.name} isn't for this test" }
        createStatement().use { it.execute(args[0] as String) }
        null
    } as SupportSQLiteDatabase

    private fun Connection.rows(sql: String): List<Map<String, Any?>> = createStatement().use { s ->
        val r = s.executeQuery(sql)
        buildList { while (r.next()) add((1..r.metaData.columnCount).associate { r.metaData.getColumnName(it) to r.getObject(it) }) }
    }

    private fun fakeCert(pub: PublicKey): X509Certificate = object : X509Certificate() {
        override fun getPublicKey(): PublicKey = pub
        override fun getEncoded(): ByteArray = ByteArray(0)
        override fun verify(key: PublicKey?) {}
        override fun verify(key: PublicKey?, sigProvider: String?) {}
        override fun toString(): String = "FakeCert"
        override fun checkValidity() {}
        override fun checkValidity(date: Date?) {}
        override fun getVersion(): Int = 3
        override fun getSerialNumber(): BigInteger = BigInteger.ONE
        override fun getIssuerDN(): Principal = Principal { "CN=Officina" }
        override fun getSubjectDN(): Principal = Principal { "CN=Officina" }
        override fun getNotBefore(): Date = Date(0)
        override fun getNotAfter(): Date = Date(Long.MAX_VALUE)
        override fun getTBSCertificate(): ByteArray = ByteArray(0)
        override fun getSignature(): ByteArray = ByteArray(0)
        override fun getSigAlgName(): String = "SHA256withECDSA"
        override fun getSigAlgOID(): String = "1.2.840.10045.4.3.2"
        override fun getSigAlgParams(): ByteArray? = null
        override fun getIssuerUniqueID(): BooleanArray? = null
        override fun getSubjectUniqueID(): BooleanArray? = null
        override fun getKeyUsage(): BooleanArray? = null
        override fun getBasicConstraints(): Int = -1
        override fun hasUnsupportedCriticalExtension(): Boolean = false
        override fun getCriticalExtensionOIDs(): MutableSet<String> = mutableSetOf()
        override fun getNonCriticalExtensionOIDs(): MutableSet<String> = mutableSetOf()
        override fun getExtensionValue(oid: String?): ByteArray? = null
    }

    private class InMemorySharedPrefs : SharedPreferences {
        private val data = LinkedHashMap<String, Any?>()
        override fun getAll(): MutableMap<String, *> = HashMap(data)
        override fun getString(key: String, defValue: String?): String? = data[key] as? String ?: defValue
        override fun getStringSet(key: String, defValues: MutableSet<String>?): MutableSet<String>? =
            @Suppress("UNCHECKED_CAST") (data[key] as? MutableSet<String>) ?: defValues
        override fun getInt(key: String, defValue: Int): Int = data[key] as? Int ?: defValue
        override fun getLong(key: String, defValue: Long): Long = data[key] as? Long ?: defValue
        override fun getFloat(key: String, defValue: Float): Float = data[key] as? Float ?: defValue
        override fun getBoolean(key: String, defValue: Boolean): Boolean = data[key] as? Boolean ?: defValue
        override fun contains(key: String): Boolean = key in data
        override fun registerOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener?) {}
        override fun unregisterOnSharedPreferenceChangeListener(listener: SharedPreferences.OnSharedPreferenceChangeListener?) {}
        override fun edit(): SharedPreferences.Editor = object : SharedPreferences.Editor {
            private val pending = LinkedHashMap<String, Any?>()
            private var clearAll = false
            override fun putString(key: String, value: String?) = apply { pending[key] = value }
            override fun putStringSet(key: String, values: MutableSet<String>?) = apply { pending[key] = values }
            override fun putInt(key: String, value: Int) = apply { pending[key] = value }
            override fun putLong(key: String, value: Long) = apply { pending[key] = value }
            override fun putFloat(key: String, value: Float) = apply { pending[key] = value }
            override fun putBoolean(key: String, value: Boolean) = apply { pending[key] = value }
            override fun remove(key: String) = apply { pending[key] = null }
            override fun clear() = apply { clearAll = true }
            override fun commit(): Boolean { apply(); return true }
            override fun apply() {
                if (clearAll) data.clear()
                for ((k, v) in pending) if (v == null) data.remove(k) else data[k] = v
            }
        }
    }
}
