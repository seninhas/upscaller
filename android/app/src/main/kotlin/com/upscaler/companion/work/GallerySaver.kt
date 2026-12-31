package com.upscaler.companion.work

import android.Manifest
import android.content.ContentResolver
import android.content.ContentValues
import android.content.Context
import android.content.pm.PackageManager
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import androidx.annotation.RequiresApi
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.Arrived
import com.upscaler.companion.data.Arriving
import com.upscaler.companion.data.PartFile
import com.upscaler.companion.data.PcQueueItem
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File
import java.io.OutputStream
import java.util.concurrent.TimeUnit

/**
 * Downloads a finished upscaled (or original downloaded) file from the Windows PC
 * into the Android Gallery (`Pictures/Officina` or `Movies/Officina`). It shows up there once it
 * is whole; what has arrived of it before waits for the next try.
 */
object GallerySaver {
    internal const val GALLERY_FOLDER = "Officina"

    /** For a file that need not be a picture or a video: it goes where its kind belongs. */
    const val ANY_FILE = "file"

    /** Where a file goes. */
    internal enum class Shelf {
        PICTURES,
        MOVIES,
        DOWNLOADS;

        val folder: String
            get() = when (this) {
                PICTURES -> Environment.DIRECTORY_PICTURES
                MOVIES -> Environment.DIRECTORY_MOVIES
                DOWNLOADS -> Environment.DIRECTORY_DOWNLOADS
            }

        val path: String get() = "$folder/$GALLERY_FOLDER"

        companion object {
            fun of(mime: String): Shelf = when {
                // The gallery doesn't show drawings.
                mime.startsWith("image/") && mime != "image/svg+xml" -> PICTURES
                mime.startsWith("video/") -> MOVIES
                else -> DOWNLOADS
            }
        }
    }

    /** Result of saving a media file to the Android gallery. */
    data class SavedMedia(val summary: String, val uri: Uri?, val mime: String)

    /** The folder that a file of this type went to. */
    fun shelfOf(mime: String?): String = Shelf.of(mime.orEmpty()).path

    /** Android 8 and 9 only let an app into the gallery's folders once the user agreed. */
    fun mayWrite(context: Context): Boolean = Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q ||
        context.checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE) == PackageManager.PERMISSION_GRANTED

    suspend fun saveItem(
        context: Context,
        item: PcQueueItem,
        onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
    ): String {
        val app = context.applicationContext as UpscalerApp
        val filename = item.outputName ?: item.name.ifBlank { "upscaled_${item.id}" }
        return save(context, "item-${item.id}", filename, item.kind) { app.api.downloadOutput(app.vault.current(), item.id, it, onProgress) }
    }

    /**
     * Saves what [download] gets as [filename], and says where it went. If the connection is
     * lost, saving it again under the same [id] goes on from there.
     */
    suspend fun save(
        context: Context,
        id: String,
        filename: String,
        kind: String?,
        download: suspend (Arriving) -> Unit,
    ): String = saveWithUri(context, id, filename, kind, download).summary

    /**
     * Saves what [download] gets as [filename], returning the user-facing summary, MediaStore
     * content [Uri] (on Android 10+), and MIME type.
     */
    suspend fun saveWithUri(
        context: Context,
        id: String,
        filename: String,
        kind: String?,
        download: suspend (Arriving) -> Unit,
    ): SavedMedia = withContext(Dispatchers.IO) {
        val isImage = kind == "image" || filename.lowercase().let {
            it.endsWith(".png") || it.endsWith(".jpg") || it.endsWith(".jpeg") || it.endsWith(".webp") || it.endsWith(".avif")
        }
        val mime = if (kind == ANY_FILE) {
            MimeTypeMap.getSingleton().getMimeTypeFromExtension(filename.substringAfterLast('.', "").lowercase()) ?: "application/octet-stream"
        } else {
            guessMime(filename, isImage)
        }
        val shelf = Shelf.of(mime)
        val safeId = id.replace(Regex("[^A-Za-z0-9._-]"), "_")
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val notes = File(context.filesDir, "saving").apply { mkdirs() }
            val old = System.currentTimeMillis() - TimeUnit.DAYS.toMillis(3)
            notes.listFiles()?.filter { it.name != safeId && it.lastModified() < old }?.forEach { PendingEntry(context.contentResolver, it).discard() }
            val entry = PendingEntry(context.contentResolver, File(notes, safeId), filename, mime)
            var publishedUri: Uri? = null
            keepIfLost(entry::discard) {
                download(entry)
                publishedUri = entry.publish()
            }
            SavedMedia("Saved to ${shelf.path}/$filename", publishedUri, mime)
        } else {
            // On the same storage as the gallery, but where it doesn't look.
            val part = File(File(context.externalCacheDir ?: context.cacheDir, "saving").apply { mkdirs() }, safeId)
            val arriving = PartFile(part)
            val gallery = Environment.getExternalStoragePublicDirectory(shelf.folder)
            val folder = File(gallery, GALLERY_FOLDER)
            var target = File(folder, filename)
            keepIfLost(arriving::delete) {
                download(arriving)
                folder.mkdirs()
                target = freeName(folder, filename)
                check(part.renameTo(target)) { "The file couldn't be put into $folder" }
                arriving.delete()
            }
            MediaScannerConnection.scanFile(context, arrayOf(target.path), null, null)
            SavedMedia("Saved to ${target.absolutePath}", null, mime)
        }
    }

    /** [filename] in [folder], or with a number where that is taken, as newer Android does by itself. */
    internal fun freeName(folder: File, filename: String): File {
        val dot = filename.lastIndexOf('.').takeIf { it > 0 } ?: filename.length
        val (stem, ending) = filename.take(dot) to filename.drop(dot)
        return generateSequence(0) { it + 1 }
            .map { File(folder, if (it == 0) filename else "$stem ($it)$ending") }
            .first { !it.exists() }
    }

    private suspend fun keepIfLost(discard: () -> Unit, work: suspend () -> Unit) {
        try {
            work()
        } catch (e: Exception) {
            if (e !is CancellationException && !ApiClient.isLost(e)) discard()
            throw e
        }
    }

    fun guessMime(filename: String, isImage: Boolean): String =
        when (filename.substringAfterLast('.', "").lowercase()) {
            "png" -> "image/png"
            "jpg", "jpeg" -> "image/jpeg"
            "webp" -> "image/webp"
            "avif" -> "image/avif"
            "mp4", "m4v" -> "video/mp4"
            "mkv" -> "video/x-matroska"
            "webm" -> "video/webm"
            "mov" -> "video/quicktime"
            else -> if (isImage) "image/png" else "video/mp4"
        }
}

/**
 * An entry of the gallery that only this app sees until it is published. [note] keeps which one it
 * is, and the version of the file it is part of. Android removes forgotten ones after a week.
 */
@RequiresApi(Build.VERSION_CODES.Q)
private class PendingEntry(
    private val resolver: ContentResolver,
    private val note: File,
    private val filename: String = "",
    private val mime: String = "",
) : Arriving {
    private fun noted(): Pair<Uri, String>? {
        val lines = runCatching { note.readLines() }.getOrNull()?.takeIf { it.isNotEmpty() } ?: return null
        return Uri.parse(lines[0]) to lines.getOrElse(1) { "" }
    }

    override fun arrived(): Arrived? {
        val (uri, version) = noted() ?: return null
        if (version.isEmpty()) return null
        // Gone if Android or the user removed it.
        val bytes = runCatching { resolver.openFileDescriptor(uri, "r")?.use { it.statSize } }.getOrNull() ?: return null
        return Arrived(bytes, version)
    }

    override fun open(from: Long, version: String?): OutputStream {
        if (from == 0L) {
            discard()
            val shelf = GallerySaver.Shelf.of(mime)
            val volume = MediaStore.VOLUME_EXTERNAL_PRIMARY
            val values = ContentValues().apply {
                put(MediaStore.MediaColumns.DISPLAY_NAME, filename)
                put(MediaStore.MediaColumns.MIME_TYPE, mime)
                put(MediaStore.MediaColumns.RELATIVE_PATH, shelf.path)
                put(MediaStore.MediaColumns.IS_PENDING, 1)
            }
            val collection = when (shelf) {
                GallerySaver.Shelf.PICTURES -> MediaStore.Images.Media.getContentUri(volume)
                GallerySaver.Shelf.MOVIES -> MediaStore.Video.Media.getContentUri(volume)
                GallerySaver.Shelf.DOWNLOADS -> MediaStore.Downloads.getContentUri(volume)
            }
            val uri = resolver.insert(collection, values) ?: error("Could not create MediaStore entry")
            note.writeText("$uri\n${version.orEmpty()}")
        }
        val (uri, _) = noted() ?: error("Could not create MediaStore entry")
        return resolver.openOutputStream(uri, if (from == 0L) "w" else "wa") ?: error("Could not open MediaStore output stream")
    }

    fun publish(): Uri {
        val (uri, _) = noted() ?: error("The file is gone")
        val changed = resolver.update(uri, ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }, null, null)
        check(changed > 0) { "The file is gone" }
        note.delete()
        return uri
    }

    fun discard() {
        noted()?.let { (uri, _) -> runCatching { resolver.delete(uri, null, null) } }
        note.delete()
    }
}
