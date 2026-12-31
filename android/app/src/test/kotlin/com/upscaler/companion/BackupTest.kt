package com.upscaler.companion

import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.BackupNote
import com.upscaler.companion.data.PendingIngestDb
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.Shot
import com.upscaler.companion.work.BackupWorker
import kotlinx.coroutines.runBlocking
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.SocketPolicy
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import org.junit.rules.Timeout
import java.io.ByteArrayInputStream
import java.io.File
import java.io.FileInputStream
import java.io.IOException
import java.net.InetAddress
import java.net.URLDecoder
import java.sql.DriverManager
import java.time.ZoneId
import kotlin.random.Random

/** Copying this phone's pictures and videos to the PC. */
class BackupTest {
    @get:Rule
    val patience: Timeout = Timeout.seconds(60)

    @get:Rule
    val folder = TemporaryFolder()
    private val server = MockWebServer()
    private lateinit var cfg: ServerConfig
    private val content = Random(5).nextBytes(400_000)
    private val api = ApiClient(phoneId = "phone-aaaaaaaaaaaa", pieceBytes = 150_000)
    private val sum = "a".repeat(64)

    @Before
    fun start() {
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        cfg = ServerConfig("127.0.0.1", server.port, "0123456789abcdef")
    }

    @After
    fun stop() = server.shutdown()

    private fun answer(code: Int, body: String) = server.enqueue(MockResponse().setSocketPolicy(SocketPolicy.EXPECT_CONTINUE).setResponseCode(code).setBody(body))

    private suspend fun send(beforeEachPiece: () -> Unit = {}) {
        val file = File(folder.root, "f").apply { writeBytes(content) }
        api.backUp(cfg, sum, file.length(), "Sæson 1+1%.jpg", "2026-12", 5, { FileInputStream(file) }, beforeEachPiece)
    }

    @Test
    fun whatThePcHasIsNotSent() = runBlocking {
        answer(200, """{"done":true}""")
        send()
        val asked = server.takeRequest()
        assertEquals("GET" to "/api/v1/backup/piece", asked.method to asked.path)
        assertEquals(sum, asked.getHeader("X-Checksum"))
        assertEquals("phone-aaaaaaaaaaaa", asked.getHeader("X-Phone-Id"))
        assertEquals(1, server.requestCount)
    }

    @Test
    fun itGoesOnWhereItStoppedInPieces() = runBlocking {
        answer(200, """{"offset":100000}""")
        answer(200, """{"offset":250000}""")
        answer(202, """{"done":true}""")
        var looked = 0
        send { looked++ }
        server.takeRequest()
        val (first, second) = server.takeRequest() to server.takeRequest()
        assertArrayEquals(content.copyOfRange(100_000, 250_000), first.body.readByteArray())
        assertArrayEquals(content.copyOfRange(250_000, 400_000), second.body.readByteArray())
        assertEquals(listOf("100000", "400000", "2026-12", "5"), listOf("X-Offset", "X-File-Size", "X-Month", "X-Taken-Ms").map { first.getHeader(it) })
        val name = first.getHeader("X-Name")!!
        assertTrue(name, name.all { it.code in 0x21..0x7e } && '+' !in name)
        assertEquals("Sæson 1+1%.jpg", URLDecoder.decode(name, "UTF-8"))
        // Whether there is still Wi-Fi is looked at before each piece.
        assertEquals(2, looked)
    }

    @Test
    fun leavingWifiStopsItBeforeTheNextPiece() = runBlocking {
        answer(200, """{"offset":0}""")
        answer(200, """{"offset":150000}""")
        var looked = 0
        val e = runCatching { send { if (++looked == 2) throw IOException("left") } }.exceptionOrNull()
        assertEquals("left", e?.message)
        assertEquals(2, server.requestCount)
    }

    @Test
    fun aFullPcSaysSoAndIsAskedAgainLater() = runBlocking {
        answer(200, """{"offset":0}""")
        answer(507, """{"error":"only 3 GB free"}""")
        val full = runCatching { send() }.exceptionOrNull() as ApiClient.PcException
        assertEquals(507 to "only 3 GB free", full.code to full.message)
        assertTrue(!full.isFinal)
    }

    private fun shot(id: Long, added: Long = id, bytes: Long = 10, folder: String = "DCIM/Camera/", taken: Long? = null) =
        Shot(id, false, "$id.jpg", bytes, added, modifiedSec = 1_735_689_600, takenMs = taken, folder = folder)

    @Test
    fun itPicksWhatIsNewAndNotFromThePc() {
        val all = listOf(shot(1), shot(3), shot(2), shot(4, folder = "Pictures/Officina/"), shot(5, bytes = 0), shot(6, folder = "/storage/emulated/0/Movies/Officina"))
        assertEquals(listOf(3L, 2L, 1L), Shot.toSend(all, emptySet(), 0).map { it.id })
        assertEquals(listOf(3L), Shot.toSend(all, setOf(shot(2).key), 2).map { it.id })
        // A changed file counts as a new one.
        assertEquals(1, Shot.toSend(listOf(shot(2, bytes = 11)), setOf(shot(2).key), 0).size)
    }

    @Test
    fun theMonthIsThatOfThePhone() {
        val newYear = shot(1, taken = 1_735_689_600_000)
        assertEquals("2025-01", newYear.month(ZoneId.of("UTC")))
        assertEquals("2024-12", newYear.month(ZoneId.of("America/New_York")))
        assertEquals("2025-01", shot(1, taken = 0).month(ZoneId.of("UTC")))
    }

    @Test
    fun sumsAreThoseOfThePc() = runBlocking {
        assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" to 3L, BackupWorker.sumOf(ByteArrayInputStream("abc".toByteArray())))
    }

    @Test
    fun theNoteSurvivesBeingSaved() {
        val note = BackupNote(done = 3, left = 2, refused = 1, finishedMs = 9, problem = "full")
        assertEquals(note, BackupNote.parse(note.toJson()))
        assertEquals(BackupNote(), BackupNote.parse(BackupNote().toJson()))
        assertEquals(BackupNote(), BackupNote.parse(null))
        assertEquals(BackupNote(), BackupNote.parse("nonsense"))
    }

    @Test
    fun theListOfSentFilesIsAddedToTheDatabase() {
        DriverManager.getConnection("jdbc:sqlite::memory:").use { db ->
            db.createStatement().use { it.execute("CREATE TABLE pending_ingest (id INTEGER PRIMARY KEY)") }
            db.createStatement().use { it.execute("INSERT INTO pending_ingest (id) VALUES (1)") }
            PendingIngestDb.MIGRATION_9_10.migrate(db.asRoom())
            assertEquals(listOf(mapOf("oldPhoto" to 0, "faces" to 0)), db.rows("SELECT oldPhoto, faces FROM pending_ingest"))
            val columns = db.rows("PRAGMA table_info(backed_up)").map { c -> listOf("name", "type", "notnull", "pk").map { c[it] } }
            assertEquals(listOf(listOf("mediaKey", "TEXT", 1, 1), listOf("refusal", "TEXT", 0, 0)), columns)
        }
    }
}
