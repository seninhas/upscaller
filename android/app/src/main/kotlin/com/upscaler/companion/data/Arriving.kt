package com.upscaler.companion.data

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

/**
 * Brings a finished file into the app's cache, for another app or the picture viewer, and goes on
 * from what is there of it. [bytes] is its size if that is known: a file that has it is complete.
 */
suspend fun fetchFinished(
    app: UpscalerApp,
    key: String,
    name: String,
    bytes: Long? = null,
    onProgress: (done: Long, total: Long) -> Unit,
): File = withContext(Dispatchers.IO) {
    // Sharing it and looking at it may want the same file at once.
    fetching.getOrPut(key) { Mutex() }.withLock {
        val root = File(app.cacheDir, "shared").apply { mkdirs() }
        // What was fetched before has long been taken by the other app.
        root.listFiles()?.filter { dir -> dir.name != key && dir.walk().maxOf { it.lastModified() } < System.currentTimeMillis() - 3_600_000 }?.forEach { it.deleteRecursively() }
        val target = File(File(root, key).apply { mkdirs() }, name.replace(Regex("[\\\\/:*?\"<>|]"), "_").ifBlank { "file" })
        if (bytes != null && target.isFile && target.length() == bytes) return@withLock target
        for (left in 2 downTo 0) {
            try {
                app.api.downloadFromLibrary(app.vault.current(), key, PartFile(target), onProgress)
                break
            } catch (e: Exception) {
                if (left == 0 || !ApiClient.isLost(e)) throw e
                delay(2_000)
            }
        }
        target
    }
}
