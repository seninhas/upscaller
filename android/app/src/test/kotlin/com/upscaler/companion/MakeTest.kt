package com.upscaler.companion

import androidx.compose.ui.geometry.Offset
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.FinishScale
import com.upscaler.companion.data.LinkRules
import com.upscaler.companion.data.MakeKind
import com.upscaler.companion.data.MakeRequest
import com.upscaler.companion.data.PictureShape
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.ui.MaskStroke
import com.upscaler.companion.ui.packStrokes
import com.upscaler.companion.ui.unpackStrokes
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

    @Test
    fun aPaintedMaskIsKeptWhenAndroidClosesTheScreen() {
        val strokes = listOf(
            MaskStroke(listOf(Offset(0.1f, 0.2f), Offset(0.3f, 0.4f)), radius = 0.045f, erase = false),
            MaskStroke(listOf(Offset(0.5f, 1f)), radius = 0.1f, erase = true),
        )
        assertEquals(strokes, unpackStrokes(packStrokes(strokes)))
        assertEquals(emptyList<MaskStroke>(), unpackStrokes(packStrokes(emptyList())))
        val dense = List(30_000) { i -> Offset(i / 29_999f, (i % 100) / 100f) }
        val unpackedDense = unpackStrokes(packStrokes(listOf(MaskStroke(dense, 0.1f, false))))
        assertEquals(1, unpackedDense.size)
        assertTrue(unpackedDense[0].points.size in 2..20_000)
        assertEquals(dense.first(), unpackedDense[0].points.first())
        assertEquals(dense.last(), unpackedDense[0].points.last())
    }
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

    @Test
    fun makeRequestRoundTripsNewModesAndLegacyJson() {
        val animate = MakeRequest(
            prompt = "gentle ocean waves",
            shape = PictureShape.WIDE,
            best = true,
            photo = true,
            kind = MakeKind.ANIMATE,
            duration = 5,
            mask = false,
            finishScale = FinishScale.UHD4K,
            finishSmooth = true,
            finishFaces = true,
        )
        val animateJson = JSONObject(animate.toJson())
        assertEquals("animate", animateJson.getString("kind"))
        assertEquals("gentle ocean waves", animateJson.getString("prompt"))
        assertEquals("wide", animateJson.getString("shape"))
        assertEquals("best", animateJson.getString("quality"))
        assertEquals(5, animateJson.getInt("duration"))
        assertTrue(animateJson.getBoolean("photo"))
        assertFalse(animateJson.getBoolean("mask"))
        assertEquals("uhd4k", animateJson.getString("finish_scale"))
        assertTrue(animateJson.getBoolean("finish_smooth"))
        assertTrue(animateJson.getBoolean("finish_faces"))
        assertEquals(animate, MakeRequest.fromJson(animate.toJson()))

        val clip = MakeRequest(
            prompt = "drone over misty forest",
            shape = PictureShape.LANDSCAPE,
            best = false,
            photo = false,
            kind = MakeKind.CLIP,
            duration = 2,
            finishScale = FinishScale.HD,
            finishSmooth = true,
        )
        assertEquals(clip, MakeRequest.fromJson(clip.toJson()))

        val maskedEdit = MakeRequest(
            prompt = "replace sky with aurora",
            photo = true,
            kind = MakeKind.EDIT,
            mask = true,
            finishScale = FinishScale.HD,
            finishFaces = true,
        )
        val maskedJson = JSONObject(maskedEdit.toJson())
        assertEquals("edit", maskedJson.getString("kind"))
        assertTrue(maskedJson.getBoolean("photo"))
        assertTrue(maskedJson.getBoolean("mask"))
        assertEquals("hd", maskedJson.getString("finish_scale"))
        assertFalse(maskedJson.getBoolean("finish_smooth"))
        assertTrue(maskedJson.getBoolean("finish_faces"))
        assertEquals(maskedEdit, MakeRequest.fromJson(maskedEdit.toJson()))

        // Backwards compatibility with older persisted rows that omitted the new fields.
        val legacyPic = MakeRequest.fromJson("""{"prompt":"lighthouse","shape":"tall","quality":"best","photo":false}""")
        assertEquals(
            MakeRequest(
                prompt = "lighthouse",
                shape = PictureShape.TALL,
                best = true,
                photo = false,
                kind = MakeKind.PICTURE,
                duration = 3,
                mask = false,
                finishScale = FinishScale.OFF,
                finishSmooth = false,
                finishFaces = false,
            ),
            legacyPic,
        )
        val legacyEdit = MakeRequest.fromJson("""{"prompt":"snow","shape":"square","quality":"fast","photo":true}""")
        assertEquals(MakeKind.EDIT, legacyEdit.kind)
        assertTrue(legacyEdit.photo)
        assertFalse(legacyEdit.mask)
        assertEquals(FinishScale.OFF, legacyEdit.finishScale)
    }

    @Test
    fun maskUploadsAfterPhotoAndBeforeMake() = runBlocking {
        val photoBytes = byteArrayOf(1, 2, 3)
        val maskBytes = byteArrayOf(0x89.toByte(), 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A)
        val photoFile = folder.newFile("photo.jpg").apply { writeBytes(photoBytes) }
        val maskFile = folder.newFile("mask.png").apply { writeBytes(maskBytes) }

        // Direct sendMask check
        server.enqueue(MockResponse().setResponseCode(200).setBody("""{"ok":true}"""))
        api.sendMask(cfg, "mask-key-1", maskFile)
        val directMaskReq = server.takeRequest()
        assertEquals("POST", directMaskReq.method)
        assertEquals("/api/v1/make/mask", directMaskReq.path)
        assertEquals("phone-aaaaaaaaaaaa", directMaskReq.getHeader("X-Phone-Id"))
        assertEquals("mask-key-1", directMaskReq.getHeader("X-Item-Key"))
        assertEquals("mask.png", directMaskReq.getHeader("X-File-Name"))
        assertTrue(directMaskReq.getHeader("Content-Type").orEmpty().startsWith("image/png"))
        assertArrayEquals(maskBytes, directMaskReq.body.readByteArray())

        // Full make flow: GET piece offset -> POST photo -> POST mask -> POST make
        say(200, """{"offset": 0}""")
        say(202, """{"offset": 3}""")
        server.enqueue(MockResponse().setResponseCode(200).setBody("""{"ok":true}"""))
        say(202, taken)

        val reqJson = MakeRequest(
            prompt = "change jacket to red",
            photo = true,
            kind = MakeKind.EDIT,
            mask = true,
        ).toJson()
        val item = api.make(cfg, "edit-key", reqJson, photoFile, "photo.jpg", mask = maskFile)
        assertEquals(1L shl 40, item.id)

        assertEquals("GET /api/v1/ingest/piece", server.takeRequest().let { "${it.method} ${it.path}" })
        val photoReq = server.takeRequest()
        assertEquals("POST /api/v1/make/photo", "${photoReq.method} ${photoReq.path}")
        assertArrayEquals(photoBytes, photoReq.body.readByteArray())
        val maskReq = server.takeRequest()
        assertEquals("POST /api/v1/make/mask", "${maskReq.method} ${maskReq.path}")
        assertEquals("edit-key", maskReq.getHeader("X-Item-Key"))
        assertEquals("mask.png", maskReq.getHeader("X-File-Name"))
        assertArrayEquals(maskBytes, maskReq.body.readByteArray())
        val makeReq = server.takeRequest()
        assertEquals("POST /api/v1/make", "${makeReq.method} ${makeReq.path}")
        assertTrue(JSONObject(makeReq.body.readUtf8()).getBoolean("mask"))
    }
}
