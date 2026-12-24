package com.upscaler.companion

import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.IdentityProof
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.LinkRules
import com.upscaler.companion.data.PairingUri
import com.upscaler.companion.data.PartFile
import com.upscaler.companion.data.PcWaker
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.ShareTextParser
import com.upscaler.companion.work.Outcome
import kotlinx.coroutines.test.runTest
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.SocketPolicy
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.net.InetAddress
import java.net.ServerSocket
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit

class ModelsAndApiTest {

    @Test
    fun cancellingFindsTheItemByItsKey() = runTest {
        val server = MockWebServer()
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        val cfg = ServerConfig("127.0.0.1", server.port, "0123456789abcdef")
        fun item(id: Int, key: String) = """{"id":$id,"key":"$key","name":"f","kind":"video","mode":"upscale","state":"working","stage":"","summary":"","has_thumbnail":false,"has_output":false}"""
        val list = """{"items":[${item(4, "other")},${item(9, "mine")}]}"""
        server.enqueue(MockResponse().setBody(list))
        server.enqueue(MockResponse().setBody("{}"))
        ApiClient().cancelByKey(cfg, "mine")
        server.takeRequest()
        assertEquals("/api/v1/items/9/cancel", server.takeRequest().path)
        // Finished meanwhile: nothing to stop, and nothing else is.
        server.enqueue(MockResponse().setBody(list))
        ApiClient().cancelByKey(cfg, "gone")
        assertEquals(3, server.requestCount)
        server.takeRequest()
        // An upload that is taken back; an older PC doesn't know the first request.
        server.enqueue(MockResponse().setResponseCode(404))
        server.enqueue(MockResponse().setBody(list))
        server.enqueue(MockResponse().setBody("{}"))
        ApiClient().dropUpload(cfg, "mine")
        assertEquals("DELETE /api/v1/ingest/piece", server.takeRequest().let { "${it.method} ${it.path}" })
        server.takeRequest()
        assertEquals("/api/v1/items/9/cancel", server.takeRequest().path)
        server.shutdown()
    }

    @Test
    fun lanGuardAllowsPrivateLanAndBlocksPublicHosts() {
        assertTrue(LanGuard.isPrivateLanHost("192.168.1.42"))
        assertTrue(LanGuard.isPrivateLanHost("10.0.0.5"))
        assertTrue(LanGuard.isPrivateLanHost("172.16.0.10"))
        assertTrue(LanGuard.isPrivateLanHost("127.0.0.1"))
        assertTrue(LanGuard.isPrivateLanHost("my-pc.local"))

        assertFalse(LanGuard.isPrivateLanHost("8.8.8.8"))
        assertFalse(LanGuard.isPrivateLanHost("example.com"))
        assertFalse(LanGuard.isPrivateLanHost("172.32.0.1"))
        assertFalse(LanGuard.isPrivateLanHost(""))
    }

    @Test
    fun channelsAndPlaylistsAreToldFromVideos() {
        // The same links as in fetch.rs.
        for (u in listOf("https://www.youtube.com/@name", "https://m.youtube.com/@name/shorts", "https://youtube.com/channel/UC123", "https://www.tiktok.com/@name", "https://www.twitch.tv/name/videos")) {
            assertTrue(u, LinkRules.isChannel(u) && LinkRules.isCollection(u) && !LinkRules.namesOneVideo(u))
        }
        for (u in listOf("https://www.youtube.com/watch?v=abc", "https://youtu.be/abc", "https://www.tiktok.com/@name/video/1", "https://www.youtube.com/@", "https://x.com/name/status/1")) {
            assertTrue(u, !LinkRules.isCollection(u) && LinkRules.namesOneVideo(u))
        }
        for (u in listOf("https://www.youtube.com/watch?v=abc&list=PL1", "https://youtu.be/abc?list=PL1")) {
            assertTrue(u, LinkRules.isCollection(u) && LinkRules.namesOneVideo(u))
        }
        assertTrue(LinkRules.isCollection("https://www.youtube.com/playlist?list=PL1") && !LinkRules.namesOneVideo("https://www.youtube.com/playlist?list=PL1"))
    }

    @Test
    fun playlistsAndFollowsAreReadAndAsked() = runTest {
        val server = MockWebServer()
        server.enqueue(MockResponse().setBody("""{"title":"Mine","entries":[{"id":"a","url":"https://e.com/a","title":"A","seconds":3.0,"live":false},{"id":"b","url":"https://e.com/b","title":"","seconds":null,"live":true}]}"""))
        server.enqueue(MockResponse().setBody("""{"id":"0123456789abcdef","url":"https://e.com/@n","title":"N","mode":"upscale","checked":1,"error":null,"added":0}"""))
        server.enqueue(MockResponse().setBody("""{"added":2}"""))
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        val cfg = ServerConfig("127.0.0.1", server.port, "0123456789abcdef")
        val api = ApiClient()
        val list = api.playlist(cfg, "https://e.com/playlist")
        assertEquals("Mine", list.title)
        assertEquals(listOf("A", "https://e.com/b"), list.entries.map { it.title })
        assertTrue(list.entries[1].live && list.entries[1].seconds == null)
        val f = api.follow(cfg, "https://e.com/@n", IngestMode.UPSCALE)
        assertEquals(IngestMode.UPSCALE to null, f.mode to f.error)
        assertEquals(2, api.checkFollows(cfg))
        assertEquals("/api/v1/playlist", server.takeRequest().path)
        assertTrue(server.takeRequest().body.readUtf8().contains("\"mode\":\"upscale\""))
        assertEquals("/api/v1/follows/check", server.takeRequest().path)
        server.shutdown()
    }

    @Test
    fun pairingUriParsesAndRejectsNonLanHosts() {
        val valid = PairingUri.parse(
            "upscaler://pair?v=1&name=Tiago%20PC&host=192.168.1.50&port=7865&token=0123456789abcdef0123456789abcdef"
        )
        assertNotNull(valid)
        assertEquals("Tiago PC", valid!!.name)
        assertEquals("192.168.1.50", valid.host)
        assertEquals(7865, valid.port)

        assertNull(
            PairingUri.parse("upscaler://pair?v=1&name=Evil&host=8.8.8.8&port=7865&token=0123456789abcdef0123456789abcdef")
        )
        assertNull(PairingUri.parse("https://example.com"))
    }

    @Test
    fun phoneTagMatchesThePcs() {
        // The same value is in library.rs.
        assertEquals("c812e1edb64417d6", AppPrefs.phoneTagOf("0f8fad5b-d9cb-469f-a165-70867728950e"))
    }

    @Test
    fun wakeSignalIsSixTimesFfThenTheAddressSixteenTimes() {
        val p = PcWaker.magicPacket("D8:43:AE:01:02:0F")!!
        assertEquals(102, p.size)
        assertTrue(p.take(6).all { it == 0xFF.toByte() })
        assertEquals(listOf(0xD8, 0x43, 0xAE, 0x01, 0x02, 0x0F), p.takeLast(6).map { it.toInt() and 0xFF })
        assertNull(PcWaker.magicPacket("D8:43"))
        assertNull(PcWaker.magicPacket("not:an:ad:dr:es:s!"))
    }

    @Test
    fun everyStateOnThePcMeansSomethingToTheSender() {
        assertEquals(Outcome.FINISHED, Outcome.of("done"))
        assertEquals(Outcome.WAITING, Outcome.of("ready"))
        listOf("failed", "download_failed", "unusable").forEach { assertEquals(it, Outcome.FAILED, Outcome.of(it)) }
        listOf("download_waiting", "downloading", "analysing", "queued", "working").forEach { assertEquals(it, Outcome.BUSY, Outcome.of(it)) }
    }

    @Test
    fun libraryRequestsCarryThePhoneAndReadTheAnswer() = runTest {
        val server = MockWebServer()
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        val cfg = ServerConfig(host = "127.0.0.1", port = server.port, token = "0123456789abcdef")
        val api = ApiClient(phoneId = "phone-0123456789ab")
        server.enqueue(MockResponse().setBody("""{"items":[{"key":"c1","name":"a (small).mp4","state":"making","fraction":0.5,"error":null,"copy_of":"k1","preset":"phone"},{"key":"k1","name":"a.mkv","state":"ready","kind":"video","width":3840,"height":2160,"seconds":12.5,"bytes":1000,"copy_of":null,"preset":null}]}"""))
        val items = api.library(cfg)
        assertEquals(listOf("c1", "k1"), items.map { it.key })
        assertEquals(0.5f, items[0].fraction)
        assertTrue(items[1].isReady && items[1].copyOf == null && items[1].error == null)
        assertEquals("phone-0123456789ab", server.takeRequest().getHeader("X-Phone-Id"))

        server.enqueue(MockResponse().setResponseCode(202).setBody("""{"id":0,"name":"x","key":"item-key","phone":"tag"}"""))
        assertEquals("item-key", api.ingestLink(cfg, "https://example.com/a.mp4", IngestMode.QUEUE, "item-key").key)
        assertEquals("item-key", server.takeRequest().getHeader("X-Item-Key"))

        // From a PC with the version before: no features, no key.
        server.enqueue(MockResponse().setBody("""{"app":"Upscaler","host_name":"PC"}"""))
        assertTrue(api.health(cfg).run { features.isEmpty() && wake == null })
        server.enqueue(MockResponse().setBody("""{"app":"Upscaler","features":["library"],"wake":{"mac":"D8:43:AE:01:02:0F","broadcast":"192.168.1.255"}}"""))
        assertEquals("192.168.1.255", api.health(cfg).wake?.broadcast)
        server.shutdown()
    }

    @Test
    fun identityProofMatchesThePcs() {
        // The same values are in the tests of server.rs.
        assertEquals(
            "420999b51038ccb6c53445278e2dce2ecd28d8fd3880b00670c2ae6ecd8163cd",
            IdentityProof.of("0123456789abcdef0123456789abcdef", "00112233445566778899aabbccddeeff"),
        )
    }

    @Test
    fun aPcThatCannotProveItselfNeverSeesTheToken() = runTest {
        val server = MockWebServer()
        server.start()
        try {
            val cfg = ServerConfig(host = "127.0.0.1", port = server.port, token = "0123456789abcdef0123456789abcdef", pcName = "PC")
            val answers = listOf(MockResponse().setBody("""{"proof":"${"0".repeat(64)}"}"""), MockResponse().setResponseCode(404), MockResponse().setBody("hello"))
            for (answer in answers) {
                server.enqueue(answer)
                assertFalse(ApiClient().isPairedPc(cfg))
                val req = server.takeRequest()
                assertNull(req.getHeader("Authorization"))
                assertFalse(req.path!!.contains(cfg.token))
            }
        } finally {
            server.shutdown()
        }
    }

    @Test
    fun aRefusedFileIsNotSent() = runTest {
        ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { listener ->
            val bodyBytes = CompletableFuture.supplyAsync {
                listener.accept().use { socket ->
                    val input = socket.getInputStream()
                    val head = StringBuilder()
                    while (!head.endsWith("\r\n\r\n")) head.append(input.read().toChar())
                    val answer = """{"error":"too large"}"""
                    socket.getOutputStream().write(
                        "HTTP/1.1 413 Too Large\r\nContent-Length: ${answer.length}\r\nConnection: close\r\n\r\n$answer".toByteArray()
                    )
                    socket.soTimeout = 5_000
                    input.readBytes().size
                }
            }
            val file = File.createTempFile("upscaler-test-", ".mp4").apply {
                writeText("a video")
                deleteOnExit()
            }
            val cfg = ServerConfig(host = "127.0.0.1", port = listener.localPort, token = "0123456789abcdef0123456789abcdef", pcName = "PC")
            val refusal = runCatching { ApiClient().ingestFile(cfg, file, "a.mp4", IngestMode.QUEUE) }.exceptionOrNull()
            assertTrue("$refusal", refusal is ApiClient.PcException && refusal.isFinal)
            assertEquals("too large", refusal!!.message)
            assertEquals(0, bodyBytes.get(6, TimeUnit.SECONDS))
        }
    }

    @Test
    fun refusalsAreToldApartFromPassingTrouble() {
        val pc = { code: Int -> ApiClient.PcException(code, "") }
        assertTrue(listOf(400, 413, 415, 422).all { pc(it).isFinal })
        assertTrue(listOf(401, 403, 404, 429, 500, 503).none { pc(it).isFinal })
        assertTrue(pc(401).isPairingRefused && !pc(422).isPairingRefused)
    }

    @Test
    fun shareTextParserExtractsUrlsFromNoisyAppShares() {
        val youtube = "Check this out! https://youtu.be/YE7VzlLtp-4?si=abc123"
        assertEquals(listOf("https://youtu.be/YE7VzlLtp-4?si=abc123"), ShareTextParser.extractUrls(youtube))

        val tweet = "Look at this clip: https://x.com/user/status/1234567890. Amazing!"
        assertEquals(listOf("https://x.com/user/status/1234567890"), ShareTextParser.extractUrls(tweet))

        assertTrue(ShareTextParser.extractUrls("no links here").isEmpty())
    }

    @Test
    fun apiClientSendsBearerTokenAndStreamsUploadsAndDownloads() = runTest {
        val server = MockWebServer()
        server.start()
        try {
            val cfg = ServerConfig(
                host = "127.0.0.1",
                port = server.port,
                token = "0123456789abcdef0123456789abcdef",
                pcName = "TestPC",
            )
            val api = ApiClient()

            // Health check
            server.enqueue(
                MockResponse().setResponseCode(200).setBody(
                    """{"app":"Upscaler","host_name":"TestPC","gpu":"RTX 5070 Ti","has_nvenc":true,"ai_engine":"SPAN","ytdlp_ready":true,"deno_ready":true,"comfy_ready":true,"free_download_bytes":5000,"active_downloads":0,"active_upscale":false,"queued_count":0,"default_mode":"queue"}"""
                )
            )
            val h = api.health(cfg)
            assertEquals("RTX 5070 Ti", h.gpu)
            val req1 = server.takeRequest()
            assertEquals("Bearer ${cfg.token}", req1.getHeader("Authorization"))

            // Streaming file upload
            val temp = File.createTempFile("upscaler-test-", ".jpg").apply {
                writeText("fake-jpeg-bytes")
                deleteOnExit()
            }
            server.enqueue(
                MockResponse().setSocketPolicy(SocketPolicy.EXPECT_CONTINUE).setResponseCode(202).setBody(
                    """{"id":7,"name":"photo.jpg","kind":"image","mode":"upscale","state":"analysing","stage":"Reading","summary":"","has_thumbnail":false,"has_output":false}"""
                )
            )
            val item = api.ingestFile(cfg, temp, "photo.jpg", IngestMode.UPSCALE)
            assertEquals(7L, item.id)
            val req2 = server.takeRequest()
            assertEquals("photo.jpg", req2.getHeader("X-Filename"))
            assertEquals("upscale", req2.getHeader("X-Mode"))
            assertEquals("fake-jpeg-bytes", req2.body.readUtf8())

            // Output download
            server.enqueue(MockResponse().setResponseCode(200).setHeader("Content-Type", "image/jpeg").setBody("upscaled-data"))
            val out = File.createTempFile("upscaler-test-", ".out").apply { deleteOnExit() }
            api.downloadOutput(cfg, 7L, PartFile(out))
            assertEquals("upscaled-data", out.readText())
        } finally {
            server.shutdown()
        }
    }
}
