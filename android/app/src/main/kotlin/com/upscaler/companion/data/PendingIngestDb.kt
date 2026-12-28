package com.upscaler.companion.data

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import androidx.room.ColumnInfo
import androidx.room.Dao
import androidx.room.Database
import androidx.room.Entity
import androidx.room.Index
import androidx.room.Insert
import androidx.room.OnConflictStrategy
import androidx.room.PrimaryKey
import androidx.room.Query
import androidx.room.Room
import androidx.room.RoomDatabase
import androidx.room.migration.Migration
import androidx.sqlite.db.SupportSQLiteDatabase
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.withContext
import org.json.JSONArray
import java.io.File
import java.io.FileOutputStream
import java.util.UUID

/**
 * Dual offline queue persisted in SQLite (Room):
 * - [KIND_LINK]: web URLs (YouTube, X, Vimeo, direct video/picture links) queued away from Wi-Fi
 * - [KIND_MEDIA]: local images & videos staged into app-private storage so Android's temporary
 *   ACTION_SEND URI read permissions never expire before the phone reconnects to home Wi-Fi.
 * - [KIND_MAKE]: pictures to be made on the PC, some from a photo staged in the same way
 */
@Entity(
    tableName = "pending_ingest",
    indices = [Index(value = ["kind", "url"])],
)
data class PendingIngestEntity(
    @PrimaryKey(autoGenerate = true) val id: Long = 0,
    val kind: String,
    val url: String? = null,
    val stagedPath: String? = null,
    val displayName: String,
    val mimeType: String? = null,
    val sizeBytes: Long = 0,
    val modeWire: String = IngestMode.QUEUE.wire,
    val createdAtMs: Long = System.currentTimeMillis(),
    val attempts: Int = 0,
    val lastError: String? = null,
    /** The PC refused it for good. It waits for the user: sync by hand, or remove it. */
    @ColumnInfo(defaultValue = "0") val refused: Boolean = false,
    /** Its name for good, also on the PC: an item sent twice by accident is one item there. */
    @ColumnInfo(defaultValue = "") val itemKey: String = UUID.randomUUID().toString(),
    val wishStyle: String? = null,
    val wishSize: String? = null,
    /** For [KIND_MAKE]: a [MakeRequest] as the PC takes it. */
    val request: String? = null,
    /** For [KIND_MAKE]: optional staged PNG inpainting mask path. */
    val maskPath: String? = null,
    /** For [KIND_MAKE]: JSON array of local staged reference photo paths (`0..3`). */
    val refPathsJson: String? = null,
    /** For [KIND_MAKE]: optional external https:// source URL for Edit/Animate. */
    val sourceUrl: String? = null,
    /** For [KIND_MAKE]: optional contextual model override ID. */
    val modelOverride: String? = null,
) {
    val wish: Wish get() = Wish.fromWire(wishStyle, wishSize)
    val mode: IngestMode get() = IngestMode.fromWire(modeWire)
    val isLink: Boolean get() = kind == KIND_LINK
    val isMedia: Boolean get() = kind == KIND_MEDIA
    val isMake: Boolean get() = kind == KIND_MAKE
    fun refPaths(): List<String> = parseRefPathsJson(refPathsJson)

    companion object {
        const val KIND_LINK = "link"
        const val KIND_MEDIA = "media"
        const val KIND_MAKE = "make"

        fun encodeRefPathsJson(paths: List<String>): String? {
            val clean = paths.map { it.trim() }.filter { it.isNotEmpty() }.take(4)
            if (clean.isEmpty()) return null
            val arr = JSONArray()
            clean.forEach { arr.put(it) }
            return arr.toString()
        }

        fun parseRefPathsJson(raw: String?): List<String> {
            if (raw.isNullOrBlank()) return emptyList()
            return runCatching {
                val arr = JSONArray(raw)
                (0 until arr.length()).mapNotNull { i ->
                    arr.optString(i, "").trim().takeIf { it.isNotEmpty() }
                }.take(4)
            }.getOrDefault(emptyList())
        }
    }
}

/** Something the PC took and hasn't finished yet, as far as this phone knows. */
@Entity(tableName = "sent_item")
data class SentItemEntity(
    @PrimaryKey val itemKey: String,
    val name: String,
    val sentAtMs: Long = System.currentTimeMillis(),
)

@Dao
interface PendingIngestDao {
    @Query("SELECT * FROM sent_item ORDER BY sentAtMs ASC")
    suspend fun sent(): List<SentItemEntity>

    @Insert(onConflict = OnConflictStrategy.REPLACE)
    suspend fun insertSent(item: SentItemEntity)

    @Query("DELETE FROM sent_item WHERE itemKey = :key")
    suspend fun deleteSent(key: String)

    @Query("DELETE FROM sent_item WHERE sentAtMs < :before")
    suspend fun forgetSentBefore(before: Long)

    @Query("DELETE FROM sent_item")
    suspend fun forgetSent()

    @Query("SELECT * FROM pending_ingest ORDER BY createdAtMs ASC")
    fun observeAll(): Flow<List<PendingIngestEntity>>

    @Query("SELECT * FROM pending_ingest ORDER BY createdAtMs ASC")
    suspend fun getAll(): List<PendingIngestEntity>

    @Query("SELECT * FROM pending_ingest WHERE kind = :kind AND refused = 0 ORDER BY createdAtMs ASC")
    suspend fun getPendingByKind(kind: String): List<PendingIngestEntity>

    @Query("SELECT * FROM pending_ingest WHERE id = :id LIMIT 1")
    suspend fun getById(id: Long): PendingIngestEntity?

    @Query("SELECT COUNT(*) FROM pending_ingest")
    suspend fun count(): Int

    @Query("SELECT * FROM pending_ingest WHERE kind = 'link' AND url = :url LIMIT 1")
    suspend fun findByUrl(url: String): PendingIngestEntity?

    @Insert
    suspend fun insert(item: PendingIngestEntity): Long

    @Query("UPDATE pending_ingest SET attempts = attempts + 1, lastError = :error WHERE id = :id")
    suspend fun recordFailure(id: Long, error: String)

    @Query("UPDATE pending_ingest SET attempts = attempts + 1, lastError = :error, refused = 1 WHERE id = :id")
    suspend fun recordRefusal(id: Long, error: String)

    /** Gives refused items another go. */
    @Query("UPDATE pending_ingest SET refused = 0, lastError = NULL WHERE refused = 1")
    suspend fun clearRefusals()

    @Query("UPDATE pending_ingest SET modeWire = :mode, wishStyle = :style, wishSize = :size, refused = 0, lastError = NULL WHERE id = :id")
    suspend fun askAgain(id: Long, mode: String, style: String?, size: String?)

    @Query("DELETE FROM pending_ingest WHERE id = :id")
    suspend fun deleteById(id: Long)
}

@Database(entities = [PendingIngestEntity::class, SentItemEntity::class], version = 8, exportSchema = false)
abstract class PendingIngestDb : RoomDatabase() {
    abstract fun dao(): PendingIngestDao

    companion object {
        internal val MIGRATION_1_2 = object : Migration(1, 2) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN refused INTEGER NOT NULL DEFAULT 0")
            }
        }

        internal val MIGRATION_2_3 = object : Migration(2, 3) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN itemKey TEXT NOT NULL DEFAULT ''")
                db.execSQL("UPDATE pending_ingest SET itemKey = lower(hex(randomblob(16)))")
                db.execSQL("CREATE TABLE IF NOT EXISTS sent_item (itemKey TEXT NOT NULL, name TEXT NOT NULL, sentAtMs INTEGER NOT NULL, PRIMARY KEY(itemKey))")
            }
        }

        internal val MIGRATION_3_4 = object : Migration(3, 4) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN wishStyle TEXT")
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN wishSize TEXT")
            }
        }

        internal val MIGRATION_4_5 = object : Migration(4, 5) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN request TEXT")
            }
        }

        internal val MIGRATION_5_6 = object : Migration(5, 6) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL("CREATE INDEX IF NOT EXISTS `index_pending_ingest_kind_url` ON `pending_ingest` (`kind`, `url`)")
            }
        }

        internal val MIGRATION_6_7 = object : Migration(6, 7) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN maskPath TEXT")
            }
        }

        internal val MIGRATION_7_8 = object : Migration(7, 8) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN refPathsJson TEXT")
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN sourceUrl TEXT")
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN modelOverride TEXT")
            }
        }

        @Volatile
        private var instance: PendingIngestDb? = null

        fun get(context: Context): PendingIngestDb =
            instance ?: synchronized(this) {
                instance ?: Room.databaseBuilder(
                    context.applicationContext,
                    PendingIngestDb::class.java,
                    "pending_ingest.db"
                ).addMigrations(MIGRATION_1_2, MIGRATION_2_3, MIGRATION_3_4, MIGRATION_4_5, MIGRATION_5_6, MIGRATION_6_7, MIGRATION_7_8)
                    .build()
                    .also { instance = it }
            }
    }
}

/**
 * Safely copies shared `content://` URIs into app-private `filesDir/staged/` so the bytes remain
 * readable until the phone connects to home Wi-Fi and uploads them to the Windows PC.
 */
object MediaStager {
    suspend fun stageUri(context: Context, uri: Uri, mode: IngestMode, wish: Wish): PendingIngestEntity =
        withContext(Dispatchers.IO) {
            val cr = context.contentResolver
            val mime = cr.getType(uri)
            val originalName = resolveDisplayName(context, uri, mime)
            val stagedDir = File(context.filesDir, "staged").apply { mkdirs() }
            val safeExt = originalName.substringAfterLast('.', "").take(10)
            val stagedFile = File(stagedDir, "${UUID.randomUUID()}${if (safeExt.isNotEmpty()) ".$safeExt" else ""}")

            try {
                var totalBytes = 0L
                cr.openInputStream(uri)?.use { input ->
                    FileOutputStream(stagedFile).use { output ->
                        val buf = ByteArray(64 * 1024)
                        while (true) {
                            currentCoroutineContext().ensureActive()
                            val n = input.read(buf)
                            if (n <= 0) break
                            output.write(buf, 0, n)
                            totalBytes += n
                        }
                        output.flush()
                    }
                } ?: error("Could not read selected file")

                if (totalBytes <= 0L) {
                    error("Selected file is empty")
                }

                PendingIngestEntity(
                    kind = PendingIngestEntity.KIND_MEDIA,
                    stagedPath = stagedFile.absolutePath,
                    displayName = originalName,
                    mimeType = mime,
                    sizeBytes = totalBytes,
                    modeWire = mode.wire,
                    wishStyle = wish.style?.wire,
                    wishSize = wish.size?.wire,
                )
            } catch (t: Throwable) {
                runCatching { stagedFile.delete() }
                throw t
            }
        }

    /** Copies a picked reference image URI into `filesDir/staged/ref-<uuid>.<ext>`. */
    suspend fun stageRefUri(context: Context, uri: Uri): File =
        withContext(Dispatchers.IO) {
            val cr = context.contentResolver
            val mime = cr.getType(uri)
            val originalName = resolveDisplayName(context, uri, mime)
            val stagedDir = File(context.filesDir, "staged").apply { mkdirs() }
            val safeExt = originalName.substringAfterLast('.', "").take(10)
            val stagedFile = File(stagedDir, "ref-${UUID.randomUUID()}${if (safeExt.isNotEmpty()) ".$safeExt" else ""}")
            try {
                var totalBytes = 0L
                cr.openInputStream(uri)?.use { input ->
                    FileOutputStream(stagedFile).use { output ->
                        val buf = ByteArray(64 * 1024)
                        while (true) {
                            currentCoroutineContext().ensureActive()
                            val n = input.read(buf)
                            if (n <= 0) break
                            output.write(buf, 0, n)
                            totalBytes += n
                        }
                        output.flush()
                    }
                } ?: error("Could not read reference image")
                if (totalBytes <= 0L) error("Selected reference image is empty")
                stagedFile
            } catch (t: Throwable) {
                runCatching { stagedFile.delete() }
                throw t
            }
        }

    fun deleteStagedFile(item: PendingIngestEntity) {
        item.stagedPath?.let { runCatching { File(it).delete() } }
        item.maskPath?.let { runCatching { File(it).delete() } }
        item.refPaths().forEach { runCatching { File(it).delete() } }
    }

    private fun resolveDisplayName(context: Context, uri: Uri, mime: String?): String {
        context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) {
                val idx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                if (idx >= 0) {
                    val name = c.getString(idx)
                    if (!name.isNullOrBlank()) return name
                }
            }
        }
        val ext = when {
            mime == null -> "bin"
            mime.contains("jpeg") || mime.contains("jpg") -> "jpg"
            mime.contains("png") -> "png"
            mime.contains("webp") -> "webp"
            mime.contains("avif") -> "avif"
            mime.contains("gif") -> "gif"
            mime.contains("mp4") -> "mp4"
            mime.contains("webm") -> "webm"
            mime.contains("quicktime") -> "mov"
            mime.contains("matroska") -> "mkv"
            else -> "bin"
        }
        return "shared_${System.currentTimeMillis()}.$ext"
    }
}
