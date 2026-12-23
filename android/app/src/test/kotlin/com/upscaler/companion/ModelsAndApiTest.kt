package com.upscaler.companion

import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.IdentityProof
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.PairingUri
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.ShareTextParser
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
import java.io.ByteArrayOutputStream
import java.io.File
import java.net.InetAddress
import java.net.ServerSocket
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit

class ModelsAndApiTest {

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
            val out = ByteArrayOutputStream()
            val mime = api.downloadOutput(cfg, 7L, out)
            assertEquals("image/jpeg", mime)
            assertEquals("upscaled-data", out.toString("UTF-8"))
        } finally {
            server.shutdown()
        }
    }
}
