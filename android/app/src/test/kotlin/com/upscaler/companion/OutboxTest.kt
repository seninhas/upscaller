package com.upscaler.companion

import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.Parcel
import com.upscaler.companion.data.PartFile
import com.upscaler.companion.data.Received
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.work.GallerySaver
import com.upscaler.companion.work.WidgetState
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.SocketPolicy
import okio.Buffer
import org.json.JSONArray
import org.json.JSONObject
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
import java.io.OutputStream
import java.net.InetAddress
import kotlin.random.Random

/** What the PC sends to this phone, and what the widget says. */
class OutboxTest {
    @get:Rule
    val patience: Timeout = Timeout.seconds(60)

    @get:Rule
    val folder = TemporaryFolder()
    private val server = MockWebServer()
    private lateinit var cfg: ServerConfig
    private val api = ApiClient(phoneId = "phone-aaaaaaaaaaaa")

    @Before
    fun start() {
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        cfg = ServerConfig("127.0.0.1", server.port, "0123456789abcdef")
    }

    @After
    fun stop() = server.shutdown()

    @Test
    fun itListsWhatWaitsAndLeavesWhatItDoesNotKnow() = runBlocking {
        server.enqueue(
            MockResponse().setBody(
                """{"parcels":[
                {"key":"a1","name":"film.mp4","sent_unix_ms":1,"kind":"file","bytes":12},
                {"key":"b2","name":"example.org","sent_unix_ms":1,"kind":"link","text":"https://example.org/ü"},
                {"key":"c3","name":"note","sent_unix_ms":1,"kind":"text","text":"Grüße"},
                {"key":"d4","name":"new","sent_unix_ms":1,"kind":"hologram"},
                {"key":"e5","name":"empty","sent_unix_ms":1,"kind":"text"}]}"""
            )
        )
        val got = api.outbox(cfg, "Größe Phone")
        assertEquals(listOf("a1", "b2", "c3"), got.map { it.key })
        assertEquals(12L, got[0].bytes)
        assertEquals("Grüße", got[2].text)
        val asked = server.takeRequest()
        assertEquals("/api/v1/outbox", asked.path)
        assertEquals("phone-aaaaaaaaaaaa", asked.getHeader("X-Phone-Id"))
        assertTrue(asked.getHeader("X-Phone-Name")!!.all { it.code in 0x20..0x7e })

        server.enqueue(MockResponse().setBody("""{"ok":true}"""))
        api.parcelArrived(cfg, "a1")
        val told = server.takeRequest()
        assertEquals("POST" to "/api/v1/outbox/a1/arrived", told.method to told.path)
    }

    @Test
    fun aCutFileGoesOnWhereItStopped() = runBlocking {
        val content = Random(3).nextBytes(400_000)
        val file = File(folder.root, "f")
        server.enqueue(MockResponse().setBody(Buffer().write(content)).setHeader("ETag", "\"v\"").setSocketPolicy(SocketPolicy.DISCONNECT_DURING_RESPONSE_BODY))
        val e = runCatching { api.downloadParcel(cfg, "a1", PartFile(file)) }.exceptionOrNull()
        assertTrue("$e", e is IOException && ApiClient.isLost(e))
        assertEquals("/api/v1/outbox/a1/file", server.takeRequest().path)
        val got = file.length().toInt()
        server.enqueue(
            MockResponse().setResponseCode(206).setHeader("ETag", "\"v\"").setHeader("Content-Range", "bytes $got-${content.size - 1}/${content.size}")
                .setBody(Buffer().write(content.copyOfRange(got, content.size)))
        )
        api.downloadParcel(cfg, "a1", PartFile(file))
        assertEquals("bytes=$got-", server.takeRequest().getHeader("Range"))
        assertArrayEquals(content, file.readBytes())
    }

    @Test
    fun aFullPhoneIsNotALostConnection() = runBlocking {
        server.enqueue(MockResponse().setBody("x".repeat(100_000)))
        val full = object : com.upscaler.companion.data.Arriving {
            override fun arrived() = null
            override fun open(from: Long, version: String?) = object : OutputStream() {
                override fun write(b: Int) = throw IOException("ENOSPC")
            }
        }
        val e = runCatching { api.downloadParcel(cfg, "a1", full) }.exceptionOrNull()!!
        assertFalse(ApiClient.isLost(e))
        assertTrue(e.message!!, e.message!!.contains("free space"))
    }

    @Test
    fun thePcSaysWhenThereIsSomething() = runBlocking<Unit> {
        server.enqueue(
            MockResponse().setHeader("Content-Type", "text/event-stream")
                .setBody("data: {\"type\":\"something_new\"}\n\ndata: {\"type\":\"outbox\",\"phone\":\"00ff\"}\n\n")
        )
        val told = CompletableDeferred<String>()
        val source = api.subscribeEvents(cfg, {}, {}, {}, onOutbox = { told.complete(it) }, onStateChanged = {})
        assertEquals("00ff", withTimeout(10_000) { told.await() })
        source?.cancel()
    }

    @Test
    fun namesStayInTheirFolderAndOnlyWebPagesOpen() {
        fun name(n: String) = Parcel("k", Parcel.FILE, n, null, 1).fileName
        assertEquals("_.._a.jpg", name("../../a.jpg"))
        assertFalse(name("..\\..\\x/y").any { it in "\\/" })
        assertEquals("file", name("  "))
        assertEquals("Grüße.pdf", name("Grüße.pdf"))
        assertTrue(Parcel.mayOpen("https://example.org") && Parcel.mayOpen("HTTP://example.org"))
        listOf("intent://x#Intent;end", "file:///data/x", "javascript:alert(1)", "tel:1", "nuntius://pair?x").forEach { assertFalse(it, Parcel.mayOpen(it)) }
    }

    @Test
    fun theListIsKeptNewestFirst() {
        var all = emptyList<Received>()
        repeat(Received.KEPT + 5) { all = Received.add(all, Received("k$it", Parcel.TEXT, "n", text = "t$it", atMs = it.toLong())) }
        all = Received.add(all, Received("k20", Parcel.FILE, "f.pdf", uri = "content://x/1", mime = "application/pdf", atMs = 99))
        assertEquals(Received.KEPT, all.size)
        assertEquals("k20", all[0].key)
        assertEquals(1, all.count { it.key == "k20" })
        assertEquals(all, Received.list(Received.encode(all)))
        assertEquals(emptyList<Received>(), Received.list("broken"))
        assertEquals(emptyList<Received>(), Received.list(null))
    }

    private fun items(vararg o: String) = ApiClient.parseItems(JSONArray(o.joinToString(",", "[", "]")))

    @Test
    fun theWidgetNamesOnlyWhatIsThisPhones() {
        val mine = """{"id":1,"name":"mine.mp4","state":"upscaling","fraction":0.42,"phone":"me"}"""
        val other = """{"id":2,"name":"other.mp4","state":"upscaling","fraction":0.9,"phone":"you"}"""
        val done = """{"id":3,"name":"old.mp4","state":"done","phone":"me"}"""
        val one = WidgetState(away = true).withItems(items(mine, done), "me", 5)
        assertEquals("mine.mp4" to 42, one.work to one.percent)
        assertFalse(one.away)
        val both = one.withItems(items(mine, other), "me", 6)
        assertEquals("Working · 1 more", both.work)
        val idle = both.withItems(items(done), "me", 7)
        assertNull(idle.work)
        assertNull(idle.percent)
        assertEquals(both, WidgetState.parse(both.toJson()))
        assertEquals(WidgetState(), WidgetState.parse("broken"))
    }

    @Test
    fun theWidgetNeverShowsPrivateWorks() {
        fun item(key: String, more: String = "") = ApiClient.parseLibraryItem(JSONObject("""{"key":"$key","name":"$key","state":"ready","kind":"video"$more}"""))
        val shown = WidgetState().withLibrary(
            listOf(item("cub:1"), item("p", ""","adult":true"""), item("a"), item("b").copy(state = "making"), item("c"), item("d"), item("e"))
        )
        assertEquals(listOf("a", "c", "d"), shown.files.map { it.key })
        assertEquals(shown, WidgetState.parse(shown.toJson()))
    }

    @Test
    fun everyKindOfFileHasItsPlace() {
        assertEquals(GallerySaver.Shelf.PICTURES, GallerySaver.Shelf.of("image/heic"))
        assertEquals(GallerySaver.Shelf.MOVIES, GallerySaver.Shelf.of("video/x-matroska"))
        for (m in listOf("image/svg+xml", "application/pdf", "audio/mpeg", "application/octet-stream", "")) assertEquals(m, GallerySaver.Shelf.DOWNLOADS, GallerySaver.Shelf.of(m))
    }
}
