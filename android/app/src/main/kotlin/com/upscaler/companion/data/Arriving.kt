package com.upscaler.companion.data

import android.content.Context
import com.upscaler.companion.UpscalerApp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import java.io.File
import java.io.FileOutputStream
import java.io.OutputStream
import java.util.concurrent.ConcurrentHashMap

/** How much of a file is here, and what the PC calls the version it is part of. */
data class Arrived(val bytes: Long, val version: String)

/** A place for a file that arrives from the PC. What is there stays when the connection is lost. */
interface Arriving {
    /** Null when there is nothing yet, or nothing says which version it is. */
    fun arrived(): Arrived?

    /** Opens it to go on at [from], which is what has [arrived], or 0 to start over with [version]. */
    fun open(from: Long, version: String?): OutputStream
}

/** Arrives in [file], with the version in a small file beside it. */
class PartFile(private val file: File) : Arriving {
    private val note = File(file.path + ".version")

    override fun arrived(): Arrived? {
        val version = runCatching { note.readText() }.getOrNull()
        return if (version.isNullOrEmpty() || !file.isFile) null else Arrived(file.length(), version)
    }

    override fun open(from: Long, version: String?): OutputStream {
        if (from == 0L) {
            // In this order, so that no version is ever noted beside bytes of another one.
            note.delete()
            file.delete()
            if (version != null) note.writeText(version)
        }
        return FileOutputStream(file, from > 0)
    }

    fun delete() {
        note.delete()
        file.delete()
    }
}

private val fetching = ConcurrentHashMap<String, Mutex>()
private const val SHARED_CACHE_MAX_AGE_MS = 30L * 60 * 1000
private const val SHARED_CACHE_MAX_BYTES = 250L * 1024 * 1024
private const val PRIVATE_SUBDIR = "private"

/** Deletes all cached Private Cubiculum files immediately (called on vault lock or viewer exit). */
fun clearPrivateSharedCache(context: Context) {
    runCatching {
        File(File(context.cacheDir, "shared"), PRIVATE_SUBDIR).deleteRecursively()
    }
}

private fun sweepSharedCache(root: File, keepKey: String, preserve: Set<String> = emptySet()) {
    val now = System.currentTimeMillis()
    val others = root.listFiles()?.filter { it.name != keepKey && it.name !in preserve }.orEmpty()
    val remaining = mutableListOf<Triple<File, Long, Long>>()
    for (dir in others) {
        val files = dir.walk().toList()
        val lastMod = files.maxOfOrNull { it.lastModified() } ?: 0L
        if (lastMod < now - SHARED_CACHE_MAX_AGE_MS) {
            dir.deleteRecursively()
        } else {
            val size = files.filter { it.isFile }.sumOf { it.length() }
            remaining += Triple(dir, lastMod, size)
        }
    }
    var total = remaining.sumOf { it.third }
    if (total > SHARED_CACHE_MAX_BYTES) {
        for ((dir, _, size) in remaining.sortedBy { it.second }) {
            if (total <= SHARED_CACHE_MAX_BYTES) break
            dir.deleteRecursively()
            total -= size
        }
    }
}

/**
 * Brings a finished file into the app's cache, for another app or the picture viewer, and goes on
 * from what is there of it. [bytes] is its size if that is known: a file that has it is complete.
 * Private Cubiculum files are isolated under `cacheDir/shared/private/` so they can be wiped
 * immediately when the private vault locks or the viewer closes.
 */
suspend fun fetchFinished(
    app: UpscalerApp,
    key: String,
    name: String,
    bytes: Long? = null,
    includePrivate: Boolean = false,
    onProgress: (done: Long, total: Long) -> Unit,
): File = withContext(Dispatchers.IO) {
    // Sharing it and looking at it may want the same file at once.
    fetching.getOrPut(key) { Mutex() }.withLock {
        val safeKey = key.replace(Regex("[^A-Za-z0-9._-]"), "_")
        val sharedRoot = File(app.cacheDir, "shared").apply { mkdirs() }
        val root = if (includePrivate) File(sharedRoot, PRIVATE_SUBDIR).apply { mkdirs() } else sharedRoot
        sweepSharedCache(
            root = root,
            keepKey = safeKey,
            preserve = if (includePrivate) emptySet() else setOf(PRIVATE_SUBDIR),
        )
        val target = File(File(root, safeKey).apply { mkdirs() }, name.replace(Regex("[\\\\/:*?\"<>|]"), "_").ifBlank { "file" })
        if (bytes != null && target.isFile && target.length() == bytes) return@withLock target
        for (left in 2 downTo 0) {
            try {
                app.api.downloadFromLibrary(app.vault.current(), key, PartFile(target), onProgress, includePrivate = includePrivate)
                break
            } catch (e: Exception) {
                if (left == 0 || !ApiClient.isLost(e)) throw e
                delay(2_000)
            }
        }
        target
    }
}

/** Fetches the pre-upscale source image (`GET /api/v1/library/{key}/source`) into cache for Before|After compare. */
suspend fun fetchSource(
    app: UpscalerApp,
    key: String,
    name: String,
    onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
    includePrivate: Boolean = false,
): File = withContext(Dispatchers.IO) {
    fetching.getOrPut("src:$key") { Mutex() }.withLock {
        val safeKey = "src_${key.replace(Regex("[^A-Za-z0-9._-]"), "_")}"
        val sharedRoot = File(app.cacheDir, "shared").apply { mkdirs() }
        val root = if (includePrivate) File(sharedRoot, PRIVATE_SUBDIR).apply { mkdirs() } else sharedRoot
        val target = File(
            File(root, safeKey).apply { mkdirs() },
            "source_${name.replace(Regex("[\\\\/:*?\"<>|]"), "_").ifBlank { "original" }}",
        )
        if (target.isFile && target.length() > 0L) return@withLock target
        app.api.downloadLibrarySource(
            cfg = app.vault.current(),
            key = key,
            to = PartFile(target),
            onProgress = onProgress,
            includePrivate = includePrivate,
        )
        target
    }
}
