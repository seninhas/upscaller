package com.upscaler.companion

import androidx.room.migration.Migration
import androidx.sqlite.db.SupportSQLiteDatabase
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.PendingIngestDb
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.Style
import com.upscaler.companion.data.Wish
import com.upscaler.companion.data.WishedSize
import kotlinx.coroutines.test.runTest
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.lang.reflect.Proxy
import java.net.InetAddress
import java.sql.Connection
import java.sql.DriverManager

class WishTest {
    @Test
    fun wishesTravelWithLinksAndFollows() = runTest {
        val server = MockWebServer()
        server.start(InetAddress.getByName("127.0.0.1"), 0)
        val cfg = ServerConfig("127.0.0.1", server.port, "0123456789abcdef")
        val api = ApiClient()
        val item = """{"id":1,"name":"n","kind":"video","mode":"upscale","state":"waiting","stage":"","summary":"","has_thumbnail":false,"has_output":false}"""
        suspend fun sent(wish: Wish): JSONObject {
            server.enqueue(MockResponse().setResponseCode(202).setBody(item))
            api.ingestLink(cfg, "https://e.com/a", IngestMode.UPSCALE, "", wish)
            return JSONObject(server.takeRequest().body.readUtf8())
        }
        val all = sent(Wish(Style.NATURAL, WishedSize.FOUR_K))
        assertEquals("natural" to "4k", all.getString("style") to all.getString("size"))
        // Without one, the request is the same as an older app's.
        assertEquals(setOf("url", "mode"), sent(Wish()).keySet())
        assertEquals("2x", sent(Wish(size = WishedSize.TWICE)).getString("size"))

        fun follow(extra: String) = server.enqueue(MockResponse().setBody("""{"id":"0123456789abcdef","url":"https://e.com/@n","title":"N","mode":"upscale","error":null$extra}"""))
        follow(""","style":null,"size":"4k"""")
        assertEquals(Wish(size = WishedSize.FOUR_K), api.follow(cfg, "https://e.com/@n", IngestMode.UPSCALE, Wish(size = WishedSize.FOUR_K)).wish)
        assertTrue(server.takeRequest().body.readUtf8().contains("\"size\":\"4k\""))
        // From an older PC, and from one that knows more than this app.
        follow("")
        assertEquals(Wish(), api.follow(cfg, "https://e.com/@n", IngestMode.UPSCALE).wish)
        follow(""","style":"painted","size":"8k"""")
        assertEquals(Wish(), api.follow(cfg, "https://e.com/@n", IngestMode.UPSCALE).wish)
        server.shutdown()
    }

    @Test
    fun wishesAreOfferedOnlyWhereTheyDoSomething() {
        val new = setOf(AppPrefs.LIBRARY, AppPrefs.WISHES)
        assertTrue(AppPrefs.offersWishes(IngestMode.UPSCALE, new))
        assertFalse(IngestMode.entries.any { it != IngestMode.UPSCALE && AppPrefs.offersWishes(it, new) })
        assertFalse(AppPrefs.offersWishes(IngestMode.UPSCALE, setOf(AppPrefs.LIBRARY)))
    }

    /** The database of a migration, on a real SQLite. */
    private fun Connection.asRoom() = Proxy.newProxyInstance(javaClass.classLoader, arrayOf(SupportSQLiteDatabase::class.java)) { _, method, args ->
        check(method.name == "execSQL" && args.size == 1) { "${method.name} isn't for this test" }
        createStatement().use { it.execute(args[0] as String) }
        null
    } as SupportSQLiteDatabase

    private fun Connection.rows(sql: String): List<Map<String, Any?>> = createStatement().use { s ->
        val r = s.executeQuery(sql)
        buildList { while (r.next()) add((1..r.metaData.columnCount).associate { r.metaData.getColumnName(it) to r.getObject(it) }) }
    }

    @Test
    fun itemsThatWaitSurviveTheUpdate() {
        DriverManager.getConnection("jdbc:sqlite::memory:").use { db ->
            // As version 1 made it.
            db.createStatement().use {
                it.execute(
                    "CREATE TABLE pending_ingest (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, kind TEXT NOT NULL, url TEXT, stagedPath TEXT, " +
                        "displayName TEXT NOT NULL, sizeBytes INTEGER NOT NULL, modeWire TEXT NOT NULL, createdAtMs INTEGER NOT NULL, " +
                        "attempts INTEGER NOT NULL, lastError TEXT)"
                )
                it.execute("INSERT INTO pending_ingest VALUES (3, 'link', 'https://e.com/a', NULL, 'a', 0, 'upscale', 1, 2, 'x')")
                it.execute("INSERT INTO pending_ingest VALUES (4, 'media', NULL, '/staged/b', 'b.mp4', 99, 'queue', 1, 0, NULL)")
            }
            val room = db.asRoom()
            val steps: List<Migration> = listOf(
                PendingIngestDb.MIGRATION_1_2,
                PendingIngestDb.MIGRATION_2_3,
                PendingIngestDb.MIGRATION_3_4,
                PendingIngestDb.MIGRATION_4_5,
                PendingIngestDb.MIGRATION_5_6,
                PendingIngestDb.MIGRATION_6_7,
            )
            assertEquals(listOf(1 to 2, 2 to 3, 3 to 4, 4 to 5, 5 to 6, 6 to 7), steps.map { it.startVersion to it.endVersion })
            steps.take(2).forEach { it.migrate(room) }
            val before = db.rows("SELECT * FROM pending_ingest ORDER BY id")
            steps.drop(2).forEach { it.migrate(room) }
            val after = db.rows("SELECT * FROM pending_ingest ORDER BY id")
            assertEquals(before, after.map { it - "wishStyle" - "wishSize" - "request" - "maskPath" })
            assertEquals(2, after.size)
            for (row in after) {
                assertTrue("wishStyle" in row && "wishSize" in row && "maskPath" in row)
                assertNull(row["wishStyle"] ?: row["wishSize"] ?: row["maskPath"])
            }
            // What Room checks when it opens the file: any type, may be null, no default.
            val columns = db.rows("PRAGMA table_info(pending_ingest)").associateBy { it["name"] }
            for (c in listOf("wishStyle", "wishSize", "request", "maskPath")) {
                assertEquals(listOf("TEXT", 0, null), listOf("type", "notnull", "dflt_value").map { columns.getValue(c)[it] })
            }
            val indexes = db.rows("PRAGMA index_list(pending_ingest)").map { it["name"] }
            assertTrue("index_pending_ingest_kind_url" in indexes)
        }
    }
}
