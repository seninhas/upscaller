package com.upscaler.companion

import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.PartFile
import com.upscaler.companion.data.ReconnectPause
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.Style
import com.upscaler.companion.data.Wish
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest
import okhttp3.mockwebserver.SocketPolicy
import okio.Buffer
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.rules.Timeout
import java.io.File
import java.io.IOException
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlin.concurrent.thread
import kotlin.random.Random

/** Connections that are really cut in the middle, and what is sent again after that. */
class ResumeTest {
    @get:Rule
    val patience: Timeout = Timeout.seconds(60)

    @get:Rule
    val folder = TemporaryFolder()
    private val server = MockWebServer()
    private lateinit var cfg: ServerConfig
    private val content = Random(1).nextBytes(400_000)
    private val api = ApiClient(phoneId = "phone-aaaaaaaaaaaa", pieceBytes = 150_000)

    @Before
    fun start() {
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        cfg = ServerConfig("127.0.0.1", server.port, "0123456789abcdef")
    }

    @After
    fun stop() = server.shutdown()

    private fun bytes(b: ByteArray, tag: String?) = MockResponse().setBody(Buffer().write(b)).apply { if (tag != null) setHeader("ETag", tag) }

    private fun rest(b: ByteArray, from: Int, tag: String) =
        bytes(b.copyOfRange(from, b.size), tag).setResponseCode(206).setHeader("Content-Range", "bytes $from-${b.size - 1}/${b.size}")

    private suspend fun fetch(to: PartFile, onProgress: (Long, Long) -> Unit = { _, _ -> }) = api.downloadFromLibrary(cfg, "k", to, onProgress)

    /** A download of which only a part arrives; returns how much. */
    private suspend fun cutDownload(file: File, tag: String?): Int {
        server.enqueue(bytes(content, tag).setSocketPolicy(SocketPolicy.DISCONNECT_DURING_RESPONSE_BODY))
        val e = runCatching { fetch(PartFile(file)) }.exceptionOrNull()
        assertTrue("$e", e is IOException && ApiClient.isLost(e))
        assertNull(server.takeRequest().getHeader("Range"))
        val got = file.length().toInt()
        assertTrue("$got", got in 1 until content.size)
        return got
    }

    @Test
    fun aCutDownloadGoesOnWhereItStopped() = runBlocking {
        val file = File(folder.root, "a.mp4")
        val got = cutDownload(file, "\"v1\"")
        server.enqueue(rest(content, got, "\"v1\""))
        val seen = mutableListOf<Pair<Long, Long>>()
        fetch(PartFile(file)) { done, total -> seen += done to total }
        val asked = server.takeRequest()
        assertEquals("bytes=$got-", asked.getHeader("Range"))
        assertEquals("\"v1\"", asked.getHeader("If-Range"))
        assertArrayEquals(content, file.readBytes())
        // The part that was there counts.
        assertTrue(seen.first().first > got)
        assertEquals(content.size.toLong() to content.size.toLong(), seen.last())

        // Asked for once more, nothing is sent twice.
        server.enqueue(MockResponse().setResponseCode(416).setHeader("ETag", "\"v1\"").setHeader("Content-Range", "bytes */${content.size}"))
        fetch(PartFile(file))
        assertArrayEquals(content, file.readBytes())
    }

    @Test
    fun aFileThatChangedInBetweenStartsOver() = runBlocking {
        val file = File(folder.root, "a.mp4")
        cutDownload(file, "\"v1\"")
        val other = Random(2).nextBytes(100_000)
        server.enqueue(bytes(other, "\"v2\""))
        fetch(PartFile(file))
        assertEquals("\"v1\"", server.takeRequest().getHeader("If-Range"))
        assertArrayEquals(other, file.readBytes())

        // One that ignores If-Range isn't trusted either: not another version, not another place.
        for (wrong in listOf(rest(other, 5, "\"v3\""), rest(other, 7, "\"v2\""), MockResponse().setResponseCode(416))) {
            file.writeBytes(other.copyOf(5))
            server.enqueue(wrong)
            server.enqueue(bytes(content, "\"v3\""))
            fetch(PartFile(file))
            assertEquals("bytes=5-", server.takeRequest().getHeader("Range"))
            assertNull(server.takeRequest().getHeader("Range"))
            assertArrayEquals(content, file.readBytes())
            PartFile(file).open(0, "\"v2\"").use { it.write(other) }
        }
    }

    @Test
    fun anOlderPcCannotSayWhichFileItIsSoItStartsOver() = runBlocking {
        val file = File(folder.root, "a.mp4")
        cutDownload(file, null)
        assertNull(PartFile(file).arrived())
        server.enqueue(bytes(content, null))
        fetch(PartFile(file))
        assertNull(server.takeRequest().getHeader("Range"))
        assertArrayEquals(content, file.readBytes())
    }

    @Test
    fun onlyALostConnectionIsWorthAnotherTry() = runBlocking {
        val file = File(folder.root, "a.mp4")
        val got = cutDownload(file, "\"v1\"")
        for ((code, lost) in listOf(404 to false, 410 to false, 401 to false, 503 to true)) {
            server.enqueue(MockResponse().setResponseCode(code).setBody("""{"error":"no"}"""))
            val e = runCatching { fetch(PartFile(file)) }.exceptionOrNull()!!
            assertEquals("$code", lost, ApiClient.isLost(e))
            assertEquals("no", e.message)
            assertEquals(got.toLong(), file.length())
        }
        // Nor is a phone without space for it.
        server.enqueue(bytes(content, "\"v1\""))
        val nowhere = PartFile(File(folder.root, "not/there"))
        assertFalse(ApiClient.isLost(runCatching { fetch(nowhere) }.exceptionOrNull()!!))
    }

    @Test
    fun stoppingADownloadEndsItAtOnce() = runBlocking {
        val file = File(folder.root, "a.mp4")
        // Would take 20 seconds. The server only stops between two parts, and gives up on that after 5.
        server.enqueue(bytes(content, "\"v1\"").throttleBody(10_000, 500, TimeUnit.MILLISECONDS))
        val some = CompletableDeferred<Unit>()
        val job = launch(Dispatchers.IO) { fetch(PartFile(file)) { _, _ -> some.complete(Unit) } }
        some.await()
        withTimeout(2_000) { job.cancelAndJoin() }
        assertTrue(file.length() in 1..60_000)
    }

    /** As the PC does it: keeps what arrives, and says where to go on. */
    private inner class Pc(val resumes: Boolean = true) : Dispatcher() {
        val file = Buffer()
        val requests = mutableListOf<RecordedRequest>()

        override fun peek() = MockResponse().setSocketPolicy(SocketPolicy.EXPECT_CONTINUE)

        override fun dispatch(request: RecordedRequest): MockResponse {
            requests += request
            val taken = """{"id":7,"name":"f","kind":"video","mode":"upscale","state":"analysing","stage":"","summary":"","has_thumbnail":false,"has_output":false}"""
            if (request.path == "/api/v1/ingest/upload") {
                file.clear()
                file.write(request.body.clone().readByteArray())
                return MockResponse().setResponseCode(202).setBody(taken)
            }
            if (!resumes) return MockResponse().setResponseCode(404).setBody("""{"error":"Not found"}""")
            if (request.method == "POST") {
                if (request.getHeader("X-Offset")!!.toLong() != file.size) return MockResponse().setResponseCode(409).setBody("""{"offset":${file.size}}""")
                file.write(request.body.clone().readByteArray())
                if (file.size == request.getHeader("X-File-Size")!!.toLong()) return MockResponse().setResponseCode(202).setBody(taken)
            }
            return MockResponse().setBody("""{"offset":${file.size}}""")
        }

        fun posts() = requests.filter { it.method == "POST" }
    }

    /** Stands between the phone and [server], and cuts the line after [bytes] from the phone. */
    private fun cutAfter(bytes: Int): ServerSocket {
        val listener = ServerSocket(0, 5, InetAddress.getByName("127.0.0.1"))
        val left = AtomicInteger(bytes)
        thread(isDaemon = true) {
            runCatching {
                while (true) {
                    val phone = listener.accept()
                    val pc = Socket("127.0.0.1", server.port)
                    thread(isDaemon = true) { runCatching { pc.getInputStream().copyTo(phone.getOutputStream()) } }
                    thread(isDaemon = true) {
                        val buf = ByteArray(1024)
                        runCatching {
                            while (left.get() > 0) {
                                val n = phone.getInputStream().read(buf)
                                if (n < 0) break
                                pc.getOutputStream().write(buf, 0, n)
                                left.addAndGet(-n)
                            }
                        }
                        phone.close()
                        pc.close()
                    }
                }
            }
        }
        return listener
    }

    private suspend fun send(file: File, resume: Boolean = true, onProgress: (Long, Long) -> Unit = { _, _ -> }) =
        api.ingestFile(cfg, file, "f.mp4", IngestMode.UPSCALE, "key-1234567890abcdef", Wish(Style.SHARP, oldPhoto = true), resume, onProgress)

    @Test
    fun aFileIsSentInPiecesAndGoesOnAfterACut() = runBlocking {
        val file = File(folder.root, "f.mp4").apply { writeBytes(content) }
        val pc = Pc()
        server.dispatcher = pc
        cutAfter(200_000).use { line ->
            val straight = cfg
            cfg = ServerConfig("127.0.0.1", line.localPort, straight.token)
            val e = runCatching { send(file) }.exceptionOrNull()
            assertTrue("$e", e is IOException && ApiClient.isLost(e))
            cfg = straight
        }
        // The first piece is there, and of the second one what got through before the cut.
        withTimeout(5_000) { while (pc.file.size <= 150_000) delay(10) }
        val had = pc.file.size
        assertTrue("$had", had < 200_000)
        pc.requests.clear()

        val seen = mutableListOf<Long>()
        assertEquals(7L, send(file) { at, _ -> seen += at }.id)
        assertArrayEquals(content, pc.file.readByteArray())
        assertEquals(listOf("$had", "${had + 150_000}"), pc.posts().map { it.getHeader("X-Offset") })
        assertTrue(seen.first() > had && seen.last() == content.size.toLong())
        val first = pc.posts().first()
        assertEquals(listOf("400000", "f.mp4", "upscale", "sharp", null, "1", null, "key-1234567890abcdef"), listOf("X-File-Size", "X-Filename", "X-Mode", "X-Style", "X-Size", "X-Old-Photo", "X-Faces", "X-Item-Key").map(first::getHeader))
    }

    @Test
    fun thePcHasTheLastWordOnWhereToGoOn() = runBlocking {
        val file = File(folder.root, "f.mp4").apply { writeBytes(content) }
        // Its first answer is out of date: an older connection still wrote.
        val pc = object : Dispatcher() {
            val offsets = mutableListOf<String?>()
            override fun peek() = MockResponse().setSocketPolicy(SocketPolicy.EXPECT_CONTINUE)
            override fun dispatch(request: RecordedRequest): MockResponse {
                if (request.method == "GET") return MockResponse().setBody("""{"offset":100}""")
                offsets += request.getHeader("X-Offset")
                return MockResponse().setResponseCode(409).setBody("""{"error":"The file isn't whole yet","offset":${offsets.size}}""")
            }
        }
        server.dispatcher = pc
        val e = runCatching { send(file) }.exceptionOrNull()
        assertEquals(409, (e as ApiClient.PcException).code)
        // Asked again a few times, but not for ever.
        assertEquals(listOf("100", "1", "2", "3"), pc.offsets)
    }

    @Test
    fun allUploadsUseResumablePiecesAndSkipProbeWhenResumeDisabled() = runBlocking {
        val file = File(folder.root, "f.mp4").apply { writeBytes(content) }
        // With resume = false, starts immediately at offset 0 via /api/v1/ingest/piece with no GET probe.
        val pcNoProbe = Pc(resumes = true)
        server.dispatcher = pcNoProbe
        assertEquals(7L, send(file, resume = false).id)
        assertArrayEquals(content, pcNoProbe.file.readByteArray())
        assertTrue(pcNoProbe.requests.all { it.path == "/api/v1/ingest/piece" })
        assertTrue(pcNoProbe.requests.none { it.method == "GET" })
        assertEquals(3, pcNoProbe.posts().size)

        // With resume = true, probes GET /api/v1/ingest/piece first, then streams pieces.
        val pcWithProbe = Pc(resumes = true)
        server.dispatcher = pcWithProbe
        assertEquals(7L, send(file, resume = true).id)
        assertArrayEquals(content, pcWithProbe.file.readByteArray())
        assertEquals("GET", pcWithProbe.requests.first().method)
        assertEquals("/api/v1/ingest/piece", pcWithProbe.requests.first().path)
        assertEquals(3, pcWithProbe.posts().size)
    }

    @Test
    fun thePauseGrowsWhileThePcIsAway() {
        val p = ReconnectPause()
        assertEquals(listOf(4_000L, 6_000L, 9_000L, 13_500L, 20_250L, 30_000L, 30_000L), List(7) { p.next() })
        p.reset()
        assertEquals(4_000L, p.next())
    }
}
