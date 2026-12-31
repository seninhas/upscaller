package com.upscaler.companion.data

import android.content.Context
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
import kotlinx.coroutines.flow.Flow
import org.json.JSONArray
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
    /** v1.0: optional upscale/export preset identifier. */
    val presetId: String? = null,
    /** v1.0: optional video trim start timestamp in milliseconds. */
    val trimStartMs: Long? = null,
    /** v1.0: optional video trim end timestamp in milliseconds. */
    val trimEndMs: Long? = null,
    /** v1.0: optional source Cubiculum work ID for derivations/re-edits. */
    val sourceWorkId: String? = null,
    /** v1.0: optional Film Spot JSON metadata payload. */
    val filmSpotJson: String? = null,
    /** A scanned old photo, to be repaired by the PC. */
    @ColumnInfo(defaultValue = "0") val oldPhoto: Boolean = false,
    /** With [oldPhoto]: restore faces too. */
    @ColumnInfo(defaultValue = "0") val faces: Boolean = false,
) {
    val wish: Wish get() = Wish.fromWire(wishStyle, wishSize).copy(oldPhoto = oldPhoto, faces = faces)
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

/** A picture or video of this phone that the PC has, or refused for good. */
@Entity(tableName = "backed_up")
data class BackedUpEntity(
    @PrimaryKey val mediaKey: String,
    val refusal: String? = null,
)

@Dao
interface PendingIngestDao {
    @Query("SELECT * FROM backed_up")
    suspend fun backedUp(): List<BackedUpEntity>

    @Insert(onConflict = OnConflictStrategy.REPLACE)
    suspend fun insertBackedUp(item: BackedUpEntity)

    @Query("DELETE FROM backed_up")
    suspend fun forgetBackedUp()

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

    @Query("UPDATE pending_ingest SET modeWire = :mode, wishStyle = :style, wishSize = :size, presetId = :presetId, refused = 0, lastError = NULL WHERE id = :id")
    suspend fun askAgain(id: Long, mode: String, style: String?, size: String?, presetId: String? = null)

    @Query("DELETE FROM pending_ingest WHERE id = :id")
    suspend fun deleteById(id: Long)
}

@Database(entities = [PendingIngestEntity::class, SentItemEntity::class, BackedUpEntity::class], version = 10, exportSchema = false)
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

        internal val MIGRATION_8_9 = object : Migration(8, 9) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN presetId TEXT")
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN trimStartMs INTEGER")
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN trimEndMs INTEGER")
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN sourceWorkId TEXT")
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN filmSpotJson TEXT")
            }
        }

        internal val MIGRATION_9_10 = object : Migration(9, 10) {
            override fun migrate(db: SupportSQLiteDatabase) {
                db.execSQL("CREATE TABLE IF NOT EXISTS `backed_up` (`mediaKey` TEXT NOT NULL, `refusal` TEXT, PRIMARY KEY(`mediaKey`))")
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN oldPhoto INTEGER NOT NULL DEFAULT 0")
                db.execSQL("ALTER TABLE pending_ingest ADD COLUMN faces INTEGER NOT NULL DEFAULT 0")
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
                ).addMigrations(
                    MIGRATION_1_2,
                    MIGRATION_2_3,
                    MIGRATION_3_4,
                    MIGRATION_4_5,
                    MIGRATION_5_6,
                    MIGRATION_6_7,
                    MIGRATION_7_8,
                    MIGRATION_8_9,
                    MIGRATION_9_10,
                )
                    .build()
                    .also { instance = it }
            }
    }
}
