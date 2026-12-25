package com.upscaler.companion

import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.LinkRules
import com.upscaler.companion.data.MakeRequest
import com.upscaler.companion.data.PictureShape
import com.upscaler.companion.data.ServerConfig
import kotlinx.coroutines.runBlocking
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.SocketPolicy
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.net.InetAddress
import kotlin.random.Random

/** Pictures the PC makes, and pages with pictures. */
class MakeTest {
    @get:Rule
    val folder = TemporaryFolder()
    private val server = MockWebServer()
    private lateinit var cfg: ServerConfig
    private val api = ApiClient(phoneId = "phone-aaaaaaaaaaaa", pieceBytes = 4)

    @Before
    fun start() {
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        cfg = ServerConfig("127.0.0.1", server.port, "0123456789abcdef")
    }

    @After
    fun stop() = server.shutdown()

    private fun say(code: Int, body: String) =
        server.enqueue(MockResponse().setSocketPolicy(SocketPolicy.EXPECT_CONTINUE).setResponseCode(code).setBody(body))

    private val taken = """{"id": 1099511627776, "key": "k", "phone": "p", "state": "queued"}"""

    @Test
    fun aDescriptionIsAllItTakes() = runBlocking {
        say(202, taken)
        val item = api.make(cfg, "k", MakeRequest("a \"red\" boat", PictureShape.TALL, best = true).toJson())
        assertEquals(1L shl 40, item.id)
        val asked = server.takeRequest()
        assertEquals("POST /api/v1/make k", "${asked.method} ${asked.path} ${asked.getHeader("X-Item-Key")}")
        val o = JSONObject(asked.body.readUtf8())
        assertEquals(listOf("a \"red\" boat", "tall", "best", false), listOf("prompt", "shape", "quality", "photo").map { o.get(it) })
        assertEquals(1, server.requestCount)
    }

    @Test
    fun aPhotoGoesFirstAndFromWhereItStopped() = runBlocking {
        val content = Random(1).nextBytes(10)
        val file = folder.newFile("a.jpg").apply { writeBytes(content) }
        // The PC has 3 bytes from before, takes 4, wants 4 of them again, and then the rest.
        for (at in listOf(3, 7)) say(200, """{"offset": $at}""")
        say(409, """{"offset": 5}""")
        say(200, """{"offset": 9}""")
        say(202, """{"offset": 10}""")
        say(202, taken)
        api.make(cfg, "k", MakeRequest("snow", photo = true).toJson(), file, "a.jpg")
        assertEquals("GET", server.takeRequest().method)
        for ((from, to) in listOf(3 to 7, 7 to 10, 5 to 9, 9 to 10)) {
            val r = server.takeRequest()
            assertEquals("/api/v1/make/photo $from 10 a.jpg", "${r.path} ${r.getHeader("X-Offset")} ${r.getHeader("X-File-Size")} ${r.getHeader("X-Filename")}")
            assertArrayEquals(content.copyOfRange(from, to), r.body.readByteArray())
        }
        assertEquals("/api/v1/make", server.takeRequest().path)
    }

    @Test
    fun aRefusalIsFinalAndALostConnectionIsNot() = runBlocking {
        say(422, """{"error": "Not that."}""")
        val no = runCatching { api.make(cfg, "k", MakeRequest("x").toJson()) }.exceptionOrNull() as ApiClient.PcException
        assertTrue(no.isFinal && no.message == "Not that." && !ApiClient.isLost(no))
        server.enqueue(MockResponse().setSocketPolicy(SocketPolicy.DISCONNECT_AFTER_REQUEST))
        assertTrue(ApiClient.isLost(runCatching { api.make(cfg, "k", MakeRequest("x").toJson()) }.exceptionOrNull()!!))
    }

    @Test
    fun aPageWithPicturesIsAskedAbout() = runBlocking {
        say(200, """{"gallery": true}""")
        assertTrue(api.isGallery(cfg, "https://e.org/album/1?a=b"))
        assertEquals("https://e.org/album/1?a=b", JSONObject(server.takeRequest().body.readUtf8()).get("url"))

        assertTrue(LinkRules.mayBeGallery("https://e.org/gallery/1"))
        for (not in listOf("https://e.org/a.JPG?x=1", "https://e.org/clip.mp4", "https://e.org/playlist/1", "https://www.youtube.com/@name")) {
            assertFalse(not, LinkRules.mayBeGallery(not))
        }
        // The same link as in fetch.rs.
        assertEquals("Ba\u00eda: 50% off.JPG", LinkRules.label("https://e.org/f/12?token=1#upscaler-name=Ba%C3%ADa%3A%2050%25%20off.JPG&on=https%3A%2F%2Fexample.org%2Falbum%2F1"))
        assertEquals("https://e.org/v#t=5", LinkRules.label("https://e.org/v#t=5"))
    }
}
