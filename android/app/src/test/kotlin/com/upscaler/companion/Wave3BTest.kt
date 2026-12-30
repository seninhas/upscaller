package com.upscaler.companion

import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.DuplicateUrlGuard
import com.upscaler.companion.data.FilmSpot
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.MakeKind
import com.upscaler.companion.data.MakeRequest
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PartFile
import com.upscaler.companion.data.PresetSummary
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.VideoPreTrimmer
import com.upscaler.companion.ui.GrayscalePngEncoder
import com.upscaler.companion.ui.computeMaxTilePixels
import com.upscaler.companion.ui.insertRefChipAtCursor
import kotlinx.coroutines.runBlocking
import okhttp3.Request
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.SocketPolicy
import okio.Buffer
import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.net.InetAddress
import java.util.zip.CRC32
import java.util.zip.Inflater

class Wave3BTest {
    @get:Rule
    val folder = TemporaryFolder()

    @Test
    fun grayscalePngEncoderProducesValidColorType0PngWithValidCrcsAndScanlines() {
        val width = 17
        val height = 9
        val alpha = ByteArray(width * height) { i ->
            when {
                i % 3 == 0 -> 0xFF.toByte()
                i % 3 == 1 -> 0x00.toByte()
                else -> ((i * 19) and 0xFF).toByte()
            }
        }
        val png = GrayscalePngEncoder.encode(width, height, alpha)

        // Verify 8-byte PNG signature
        val expectedSig = byteArrayOf(
            0x89.toByte(), 0x50, 0x4E, 0x47,
            0x0D, 0x0A, 0x1A, 0x0A,
        )
        assertArrayEquals(expectedSig, png.copyOfRange(0, 8))

        val dis = DataInputStream(ByteArrayInputStream(png, 8, png.size - 8))
        val idatStream = ByteArrayOutputStream()
        var sawIhdr = false
        var sawIend = false

        while (dis.available() > 0) {
            val len = dis.readInt()
            val typeBytes = ByteArray(4)
            dis.readFully(typeBytes)
            val data = ByteArray(len)
            if (len > 0) dis.readFully(data)
            val recordedCrc = dis.readInt()

            val crc = CRC32().apply {
                update(typeBytes)
                if (len > 0) update(data)
            }
            val type = String(typeBytes, Charsets.US_ASCII)
            assertEquals("CRC mismatch on chunk $type", crc.value.toInt(), recordedCrc)

            when (type) {
                "IHDR" -> {
                    sawIhdr = true
                    assertEquals(13, len)
                    val ihdr = DataInputStream(ByteArrayInputStream(data))
                    assertEquals(width, ihdr.readInt())
                    assertEquals(height, ihdr.readInt())
                    assertEquals(8, ihdr.readUnsignedByte()) // bitDepth = 8
                    assertEquals(0, ihdr.readUnsignedByte()) // colorType = 0 (Grayscale)
                    assertEquals(0, ihdr.readUnsignedByte()) // compression
                    assertEquals(0, ihdr.readUnsignedByte()) // filter
                    assertEquals(0, ihdr.readUnsignedByte()) // interlace
                }
                "IDAT" -> idatStream.write(data)
                "IEND" -> {
                    sawIend = true
                    assertEquals(0, len)
                }
            }
        }

        assertTrue("Missing IHDR", sawIhdr)
        assertTrue("Missing IEND", sawIend)

        // Inflate zlib IDAT stream and verify filter byte 0x00 + exact alpha bytes per scanline.
        val compressed = idatStream.toByteArray()
        val inflater = Inflater()
        val inflated = ByteArrayOutputStream()
        try {
            inflater.setInput(compressed)
            val buf = ByteArray(4096)
            while (!inflater.finished()) {
                val n = inflater.inflate(buf)
                if (n > 0) inflated.write(buf, 0, n) else break
            }
        } finally {
            inflater.end()
        }

        val scanlines = inflated.toByteArray()
        assertEquals((width + 1) * height, scanlines.size)
        for (y in 0 until height) {
            val rowOff = y * (width + 1)
            assertEquals("Expected PNG filter byte 0x00 on row $y", 0, scanlines[rowOff].toInt())
            val rowPixels = scanlines.copyOfRange(rowOff + 1, rowOff + 1 + width)
            val expectedRow = alpha.copyOfRange(y * width, (y + 1) * width)
            assertArrayEquals("Pixel mismatch on row $y", expectedRow, rowPixels)
        }
    }

    @Test
    fun computeMaxTilePixelsEnforcesStrict48MbCeilingAcrossSdrAndUltraHdr() {
        val overviewBytes = 1080L * 2400L * 4L // 10,368,000 bytes

        // SDR: 0 gainmap overhead -> 37.632 MB / 4 = 9.408 MP
        val sdrPixels = computeMaxTilePixels(overviewBytes, gainmapAreaRatio = 0.0, gainmapBpp = 0.0)
        assertEquals(9_408_000L, sdrPixels)
        assertTrue(overviewBytes + sdrPixels * 4L <= 48_000_000L)

        // 1/4x linear (1/16 area = 0.0625) ALPHA_8 (1 B/px) UltraHDR -> ~9.26 MP
        val quarterAlpha8Pixels = computeMaxTilePixels(overviewBytes, gainmapAreaRatio = 1.0 / 16.0, gainmapBpp = 1.0)
        assertTrue("Expected ~9.26 MP, got $quarterAlpha8Pixels", quarterAlpha8Pixels in 9_200_000L..9_300_000L)
        val quarterTotalBytes = overviewBytes + (quarterAlpha8Pixels * (4.0 + 0.0625)).toLong()
        assertTrue("Exceeded 48 MB ceiling: $quarterTotalBytes", quarterTotalBytes <= 48_000_000L)

        // Worst-case 1:1 area 4-channel UltraHDR -> ~4.70 MP (never 106.4 MB!)
        val fullRgbaPixels = computeMaxTilePixels(overviewBytes, gainmapAreaRatio = 1.0, gainmapBpp = 4.0)
        assertTrue("Expected ~4.70 MP, got $fullRgbaPixels", fullRgbaPixels in 4_650_000L..4_750_000L)
        val worstTotalBytes = overviewBytes + fullRgbaPixels * 8L
        assertTrue("Exceeded 48 MB ceiling: $worstTotalBytes", worstTotalBytes <= 48_000_000L)

        // Extreme overview size still respects 4 MB minimum tile floor cleanly.
        val floorPixels = computeMaxTilePixels(50_000_000L, gainmapAreaRatio = 1.0, gainmapBpp = 4.0)
        assertEquals(500_000L, floorPixels)
    }

    @Test
    fun presetSummaryCacheRoundTripAndMediaFiltering() {
        val presets = listOf(
            PresetSummary(id = "cinema-4k", name = "Cinema 4K", media = "video", blurb = "HEVC 10-bit", hdrCompatible = true),
            PresetSummary(id = "print-sharp", name = "Print Sharp", media = "picture", blurb = "Sharp 4K PNG", hdrCompatible = false),
            PresetSummary(id = "balanced", name = "Balanced", media = "both", blurb = "Natural 2x", hdrCompatible = true),
        )
        val encoded = AppPrefs.encodePresetsJson(presets)
        val decoded = AppPrefs.decodePresetsJson(encoded)
        assertEquals(presets, decoded)

        assertEquals(listOf("cinema-4k", "balanced"), decoded.filter { it.matchesMedia("video") }.map { it.id })
        assertEquals(listOf("print-sharp", "balanced"), decoded.filter { it.matchesMedia("picture") }.map { it.id })
        assertEquals(listOf("print-sharp", "balanced"), decoded.filter { it.matchesMedia("image") }.map { it.id })
        assertEquals(3, decoded.filter { it.matchesMedia(null) }.size)

        // Invalid JSON degrades safely to empty list.
        assertTrue(AppPrefs.decodePresetsJson("not-json").isEmpty())
    }

    @Test
    fun filmParsingMakeMetadataAndTrimPresetHeadersOverMockWebServer() = runBlocking {
        val server = MockWebServer()
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        try {
            val cfg = ServerConfig("127.0.0.1", server.port, "0123456789abcdef")
            var unlocked = true
            val api = ApiClient(phoneId = "phone-wave3b-test", isPrivateUnlocked = { unlocked })

            // 1. GET /api/v1/presets
            server.enqueue(
                MockResponse().setBody(
                    """{"presets":[{"id":"hdr-tv","name":"HDR TV","media":"video","blurb":"10-bit PQ","hdr_compatible":true},{"id":"photo-clean","name":"Photo Clean","media":"picture","blurb":"Crisp","hdr_compatible":false}]}"""
                )
            )
            val presets = api.presets(cfg)
            assertEquals(2, presets.size)
            assertTrue(presets[0].hdrCompatible)
            assertEquals("video", presets[0].media)
            assertEquals("/api/v1/presets", server.takeRequest().path)

            // 2. POST /api/v1/ingest/piece with X-Trim-Start-Ms, X-Trim-End-Ms, and X-Preset
            val tempVid = folder.newFile("clip.mp4").apply { writeBytes(ByteArray(32) { it.toByte() }) }
            server.enqueue(
                MockResponse()
                    .setSocketPolicy(SocketPolicy.EXPECT_CONTINUE)
                    .setResponseCode(202)
                    .setBody("""{"id":99,"name":"clip.mp4","kind":"video","mode":"upscale","state":"queued"}""")
            )
            api.ingestFile(
                cfg = cfg,
                file = tempVid,
                filename = "clip.mp4",
                mode = IngestMode.UPSCALE,
                key = "k-trim-1",
                presetId = "hdr-tv",
                trimStartMs = 4_250L,
                trimEndMs = 19_800L,
            )
            val pieceReq = server.takeRequest()
            assertEquals("/api/v1/ingest/piece", pieceReq.path)
            assertEquals("hdr-tv", pieceReq.getHeader("X-Preset"))
            assertEquals("4250", pieceReq.getHeader("X-Trim-Start-Ms"))
            assertEquals("19800", pieceReq.getHeader("X-Trim-End-Ms"))

            // 3. POST /api/v1/ingest/link includes "preset"
            server.enqueue(MockResponse().setResponseCode(202).setBody("""{"id":100,"name":"v","state":"queued"}"""))
            api.ingestLink(cfg, "https://example.com/v.mp4", IngestMode.UPSCALE, key = "k-link-1", presetId = "hdr-tv")
            val linkReq = server.takeRequest()
            assertEquals("hdr-tv", JSONObject(linkReq.body.readUtf8()).getString("preset"))

            // 4. POST /api/v1/make with source_work_id + film_spot (zero photo upload)
            val maskFile = folder.newFile("mask.png").apply {
                writeBytes(GrayscalePngEncoder.encode(4, 4, ByteArray(16) { 0xFF.toByte() }))
            }
            server.enqueue(MockResponse().setResponseCode(200).setBody("""{"ok":true}"""))
            server.enqueue(MockResponse().setResponseCode(202).setBody("""{"id":1099511627777,"state":"queued"}"""))
            val makeReq = MakeRequest(
                prompt = "warm golden hour sky",
                kind = MakeKind.EDIT,
                photo = false,
                mask = true,
                sourceWorkId = "work-77",
                filmSpot = FilmSpot(filmId = "film-1", shotId = "shot-3"),
            )
            api.make(
                cfg = cfg,
                key = "k-film-touchup",
                request = makeReq.toJson(),
                mask = maskFile,
                sourceWorkId = "work-77",
                filmSpotJson = FilmSpot("film-1", "shot-3").toJson(),
            )
            val maskUpload = server.takeRequest()
            assertEquals("POST /api/v1/make/mask", "${maskUpload.method} ${maskUpload.path}")
            val finalMake = server.takeRequest()
            assertEquals("POST /api/v1/make", "${finalMake.method} ${finalMake.path}")
            val makeJson = JSONObject(finalMake.body.readUtf8())
            assertEquals("work-77", makeJson.getString("source_work_id"))
            val spotObj = makeJson.getJSONObject("film_spot")
            assertEquals("film-1", spotObj.getString("film_id"))
            assertEquals("shot-3", spotObj.getString("shot_id"))

            // 5. Cubiculum Film supervision endpoints + private header + wire parity (shot_id, still_approved, is_private, private_locked_count, items)
            server.enqueue(
                MockResponse().setBody(
                    """{"films":[{"id":"film-1","name":"Neon Rain","shot_count":2,"outdated_count":1,"has_draft":true,"is_private":true,"shape":"wide","style":"35mm"}],"private_locked_count":3}"""
                )
            )
            val filmList = api.cubiculumFilmList(cfg)
            assertEquals(3, filmList.privateLockedCount)
            assertEquals(1, filmList.films.size)
            assertEquals("Neon Rain", filmList.films[0].name)
            assertTrue(filmList.films[0].isPrivate)
            assertTrue(filmList.films[0].hasDraft)
            assertEquals("wide", filmList.films[0].shape)
            assertEquals("35mm", filmList.films[0].style)
            val filmsReq = server.takeRequest()
            assertEquals("/api/v1/cubiculum/films", filmsReq.path)
            assertEquals("1", filmsReq.getHeader("X-Cubiculum-Private"))

            server.enqueue(
                MockResponse().setBody(
                    """{
                        "id":"film-1",
                        "name":"Neon Rain",
                        "style":"anamorphic 35mm",
                        "shape":"wide",
                        "is_private":true,
                        "has_draft":true,
                        "shots":[
                            {"shot_id":"s1","index":0,"start":"picture","picture":"rainy street","motion":"slow pan","still_work_id":"w1","still_approved":true,"still_fit":"Good","clip_fit":"OutOfDate","is_private":true},
                            {"shot_id":"s2","index":1,"start":"carry_on","picture":"","motion":"car drives past","still_work_id":null,"still_approved":false,"still_fit":"Missing","clip_fit":"Changed","is_private":false}
                        ]
                    }"""
                )
            )
            val detail = api.cubiculumFilm(cfg, "film-1")
            assertEquals("Neon Rain", detail.name)
            assertTrue(detail.isPrivate)
            assertTrue(detail.hasDraft)
            assertEquals("anamorphic 35mm", detail.style)
            assertEquals("wide", detail.shape)
            assertEquals(2, detail.shots.size)
            assertEquals("s1", detail.shots[0].id)
            assertTrue(detail.shots[0].approved)
            assertTrue(detail.shots[0].isPrivate)
            assertEquals("s2", detail.shots[1].id)
            assertFalse(detail.shots[1].approved)
            assertFalse(detail.shots[1].isPrivate)
            assertEquals(2, detail.outdatedCount)
            assertEquals("Good", detail.shots[0].stillFit)
            assertEquals("OutOfDate", detail.shots[0].clipFit)
            assertEquals("Missing", detail.shots[1].stillFit)
            assertEquals("Changed", detail.shots[1].clipFit)
            assertEquals("/api/v1/cubiculum/films/film-1", server.takeRequest().path)

            server.enqueue(MockResponse().setBody("""{"ok":true}"""))
            api.approveFilmShot(cfg, "film-1", "s1")
            assertEquals("POST /api/v1/cubiculum/films/film-1/shots/s1/approve", server.takeRequest().let { "${it.method} ${it.path}" })

            server.enqueue(MockResponse().setBody("""{"ok":true}"""))
            api.rerollFilmShotStill(cfg, "film-1", "s1")
            assertEquals("POST /api/v1/cubiculum/films/film-1/shots/s1/reroll-still", server.takeRequest().let { "${it.method} ${it.path}" })

            server.enqueue(MockResponse().setBody("""{"ok":true}"""))
            api.renderFilmShotClip(cfg, "film-1", "s1")
            assertEquals("POST /api/v1/cubiculum/films/film-1/shots/s1/render-clip", server.takeRequest().let { "${it.method} ${it.path}" })

            server.enqueue(MockResponse().setResponseCode(202).setBody("""{"items":[{"id":1},{"id":2}]}"""))
            assertEquals(2, api.remakeFilmOutdated(cfg, "film-1"))
            assertEquals("POST /api/v1/cubiculum/films/film-1/remake-outdated", server.takeRequest().let { "${it.method} ${it.path}" })

            server.enqueue(MockResponse().setBody("""{"ok":true}"""))
            api.buildFilmDraft(cfg, "film-1")
            assertEquals("POST /api/v1/cubiculum/films/film-1/draft", server.takeRequest().let { "${it.method} ${it.path}" })
            assertEquals("http://127.0.0.1:${server.port}/api/v1/cubiculum/films/film-1/draft", api.filmDraftUrl(cfg, "film-1"))
            assertEquals("http://127.0.0.1:${server.port}/api/v1/cubiculum/films/film-1/draft", api.libraryFileUrl(cfg, "film-draft:film-1"))

            // 5b. Private film-draft download sends X-Cubiculum-Private: 1
            val draftOut = folder.newFile("draft.mp4")
            server.enqueue(MockResponse().setResponseCode(200).setBody("mp4-draft-bytes"))
            api.downloadFromLibrary(cfg, "film-draft:film-1", PartFile(draftOut), includePrivate = true)
            assertEquals("mp4-draft-bytes", draftOut.readText())
            val draftDlReq = server.takeRequest()
            assertEquals("GET /api/v1/cubiculum/films/film-1/draft", "${draftDlReq.method} ${draftDlReq.path}")
            assertEquals("1", draftDlReq.getHeader("X-Cubiculum-Private"))

            // 5c. Cubiculum cub: pre-upscale source probe & download propagate X-Cubiculum-Private
            server.enqueue(MockResponse().setResponseCode(206).setBody("x"))
            assertTrue(api.probeLibrarySource(cfg, "cub:w1", includePrivate = true))
            val srcProbeReq = server.takeRequest()
            assertEquals("GET /api/v1/library/cub:w1/source", "${srcProbeReq.method} ${srcProbeReq.path}")
            assertEquals("1", srcProbeReq.getHeader("X-Cubiculum-Private"))

            val srcOut = folder.newFile("src.png")
            server.enqueue(MockResponse().setResponseCode(200).setBody("orig-png"))
            api.downloadLibrarySource(cfg, "cub:w1", PartFile(srcOut), includePrivate = true)
            assertEquals("orig-png", srcOut.readText())
            val srcDlReq = server.takeRequest()
            assertEquals("GET /api/v1/library/cub:w1/source", "${srcDlReq.method} ${srcDlReq.path}")
            assertEquals("1", srcDlReq.getHeader("X-Cubiculum-Private"))

            // 6. SAM 3.1 auto-mask: JSON mode sends "point":[x,y], JPEG mode sends X-Point header
            val samPng = GrayscalePngEncoder.encode(2, 2, byteArrayOf(-1, 0, 0, -1))
            server.enqueue(MockResponse().setResponseCode(200).setHeader("Content-Type", "image/png").setBody(Buffer().write(samPng)))
            val gotPng = api.autoMask(cfg, 0.25f, 0.75f, sourceWorkId = "w1")
            assertArrayEquals(samPng, gotPng)
            val samReq = server.takeRequest()
            assertEquals("POST /api/v1/make/auto-mask", "${samReq.method} ${samReq.path}")
            val samBody = JSONObject(samReq.body.readUtf8())
            assertEquals("w1", samBody.getString("source_work_id"))
            val pt = samBody.getJSONArray("point")
            assertEquals(2, pt.length())
            assertEquals(0.25, pt.getDouble(0), 1e-4)
            assertEquals(0.75, pt.getDouble(1), 1e-4)
            assertFalse(samBody.has("x"))
            assertFalse(samBody.has("y"))
            assertNull(samReq.getHeader("X-Mask-X"))
            assertNull(samReq.getHeader("X-Mask-Y"))

            server.enqueue(MockResponse().setResponseCode(409).setBody("""{"error":"gpu_busy"}"""))
            val busyErr = runCatching { api.autoMask(cfg, 0.5f, 0.25f, previewJpeg = byteArrayOf(0xFF.toByte(), 0xD8.toByte())) }.exceptionOrNull()
            assertTrue(busyErr is ApiClient.PcException && busyErr.code == 409)
            val samJpegReq = server.takeRequest()
            assertEquals("/api/v1/make/auto-mask", samJpegReq.path)
            assertEquals("0.5,0.25", samJpegReq.getHeader("X-Point"))
            assertNull(samJpegReq.getHeader("X-Mask-X"))
            assertNull(samJpegReq.getHeader("X-Mask-Y"))

            // 7. Non-ASCII filename and em-dash preset name are sanitized cleanly for OkHttp headers
            val sanitized = ApiClient.sanitizeHeaderValue("4K — Sharp 🎬.mp4")
            assertTrue("Expected printable ASCII only, got: $sanitized", sanitized.all { it.code in 0x20..0x7E })
            assertEquals("4K - Sharp.mp4", sanitized)
            assertEquals(sanitized, MediaStager.sanitizeHeaderValue("4K — Sharp 🎬.mp4"))
            // Must not throw IllegalArgumentException in OkHttp Request.Builder
            val okReq = Request.Builder()
                .url("http://127.0.0.1:${server.port}/")
                .header("X-Filename", sanitized)
                .header("X-Preset", ApiClient.sanitizeHeaderValue("4K — Sharp 🎬"))
                .build()
            assertEquals("4K - Sharp.mp4", okReq.header("X-Filename"))
            assertEquals("4K - Sharp", okReq.header("X-Preset"))

            server.enqueue(
                MockResponse()
                    .setSocketPolicy(SocketPolicy.EXPECT_CONTINUE)
                    .setResponseCode(202)
                    .setBody("""{"id":101,"name":"4K - Sharp.mp4","kind":"video","mode":"upscale","state":"queued"}""")
            )
            api.ingestFile(
                cfg = cfg,
                file = tempVid,
                filename = "4K — Sharp 🎬.mp4",
                mode = IngestMode.UPSCALE,
                key = "k-unicode-1",
                presetId = "4K — Sharp 🎬",
            )
            val uniReq = server.takeRequest()
            assertEquals("4K - Sharp.mp4", uniReq.getHeader("X-Filename"))
            assertEquals("4K - Sharp", uniReq.getHeader("X-Preset"))
        } finally {
            server.shutdown()
        }
    }

    @Test
    fun duplicateUrlGuardHeicPolicyPreTrimAndCursorChipHelpersWork() {
        // Duplicate URL detection (normalizing trailing slashes and #upscaler-name= fragments)
        val dups = DuplicateUrlGuard.findDuplicates(
            candidates = listOf("https://youtu.be/abc123/", "https://example.com/new.mp4", "https://x.com/u/status/9"),
            pendingUrls = listOf("https://youtu.be/abc123#upscaler-name=clip.mp4"),
            pcQueueUrls = listOf("https://x.com/u/status/9"),
        )
        assertEquals(setOf("https://youtu.be/abc123/", "https://x.com/u/status/9"), dups)
        assertTrue(DuplicateUrlGuard.findDuplicates(listOf("https://fresh.org/1"), emptyList(), emptyList()).isEmpty())

        // HEIC native passthrough vs legacy fallback detection
        assertTrue(MediaStager.isHeicMedia("image/heic", "IMG_1234.HEIC"))
        assertTrue(MediaStager.isHeicMedia(null, "photo.heif"))
        assertFalse(MediaStager.isHeicMedia("image/jpeg", "photo.jpg"))
        assertTrue(MediaStager.shouldPassThroughHeic(setOf("library", "heic_native")))
        assertFalse(MediaStager.shouldPassThroughHeic(setOf("library")))

        // VideoPreTrimmer >100 MB & >35% removed threshold + 1s outer IDR margin + rebasing
        assertFalse(VideoPreTrimmer.shouldPreTrim(80L * 1024 * 1024, "video/mp4", "a.mp4", 60_000L, 10_000L, 20_000L))
        assertFalse(VideoPreTrimmer.shouldPreTrim(150L * 1024 * 1024, "video/mp4", "a.mp4", 60_000L, 5_000L, 55_000L)) // only 16.7% removed
        assertFalse(VideoPreTrimmer.shouldPreTrim(150L * 1024 * 1024, "video/x-matroska", "a.mkv", 60_000L, 10_000L, 20_000L))
        assertTrue(VideoPreTrimmer.shouldPreTrim(150L * 1024 * 1024, "video/mp4", "a.mp4", 60_000L, 10_000L, 20_000L)) // 83.3% removed

        val win = VideoPreTrimmer.computeWindow(60_000L, 10_000L, 20_000L)
        assertEquals(9_000L, win.outerStartMs)
        assertEquals(21_000L, win.outerEndMs)
        val (rebasedStart, rebasedEnd) = VideoPreTrimmer.rebaseTrimHeaders(10_000L, 20_000L, actualSliceStartMs = 8_500L)
        assertEquals(1_500L, rebasedStart)
        assertEquals(11_500L, rebasedEnd)

        // [@1..@4] cursor chip insertion directly at TextFieldValue cursor position
        val inserted = insertRefChipAtCursor(
            current = TextFieldValue("Put jacket on person", selection = TextRange(4)),
            refIndex = 2,
        )
        assertEquals("Put @2 jacket on person", inserted.text)
        assertEquals(TextRange(7), inserted.selection)

        // MakeRequest round-trip with source_work_id + film_spot, omitted when null
        val plain = MakeRequest(prompt = "sky")
        assertFalse(JSONObject(plain.toJson()).has("source_work_id"))
        assertFalse(JSONObject(plain.toJson()).has("film_spot"))
        assertNull(MakeRequest.fromJson(plain.toJson()).filmSpot)

        val linked = MakeRequest(
            prompt = "fix sky",
            kind = MakeKind.EDIT,
            sourceWorkId = "w-9",
            filmSpot = FilmSpot("f-2", "s-4"),
        )
        val roundTripped = MakeRequest.fromJson(linked.toJson())
        assertEquals("w-9", roundTripped.sourceWorkId)
        assertEquals(FilmSpot("f-2", "s-4"), roundTripped.filmSpot)
        assertNotNull(ApiClient.mergeMakeMetadata("""{"prompt":"x"}""", "w-9", FilmSpot("f-2", "s-4").toJson()))
    }
}
