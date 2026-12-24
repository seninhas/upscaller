package com.upscaler.companion.work

import android.content.ContentValues
import android.content.Context
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.PcQueueItem
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File
import java.io.FileOutputStream
import java.io.OutputStream

/**
 * Downloads a finished upscaled (or original downloaded) file from the Windows PC
 * straight into the Android Gallery (`Pictures/Upscaler` or `Movies/Upscaler`).
 */
object GallerySaver {
    suspend fun saveItem(
        context: Context,
        item: PcQueueItem,
        onProgress: (done: Long, total: Long) -> Unit = { _, _ -> },
    ): String {
        val app = context.applicationContext as UpscalerApp
        val filename = item.outputName ?: item.name.ifBlank { "upscaled_${item.id}" }
        return save(context, filename, item.kind) { app.api.downloadOutput(app.vault.current(), item.id, it, onProgress) }
    }

    /** Saves what [download] writes as [filename], and says where it went. */
    suspend fun save(
        context: Context,
        filename: String,
        kind: String?,
        download: suspend (OutputStream) -> Unit,
    ): String = withContext(Dispatchers.IO) {
        val isImage = kind == "image" || filename.lowercase().let {
            it.endsWith(".png") || it.endsWith(".jpg") || it.endsWith(".jpeg") || it.endsWith(".webp") || it.endsWith(".avif")
        }
        val mime = guessMime(filename, isImage)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val collection = if (isImage) {
                MediaStore.Images.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
            } else {
                MediaStore.Video.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
            }
            val relPath = if (isImage) "${Environment.DIRECTORY_PICTURES}/Upscaler" else "${Environment.DIRECTORY_MOVIES}/Upscaler"
            val values = ContentValues().apply {
                put(MediaStore.MediaColumns.DISPLAY_NAME, filename)
                put(MediaStore.MediaColumns.MIME_TYPE, mime)
                put(MediaStore.MediaColumns.RELATIVE_PATH, relPath)
                put(MediaStore.MediaColumns.IS_PENDING, 1)
            }
            val resolver = context.contentResolver
            val uri = resolver.insert(collection, values) ?: error("Could not create MediaStore entry")
            try {
                resolver.openOutputStream(uri)?.use { out ->
                    download(out)
                } ?: error("Could not open MediaStore output stream")
                values.clear()
                values.put(MediaStore.MediaColumns.IS_PENDING, 0)
                resolver.update(uri, values, null, null)
                "Saved to $relPath/$filename"
            } catch (e: Exception) {
                resolver.delete(uri, null, null)
                throw e
            }
        } else {
            val dir = File(
                Environment.getExternalStoragePublicDirectory(
                    if (isImage) Environment.DIRECTORY_PICTURES else Environment.DIRECTORY_MOVIES
                ),
                "Upscaler"
            ).apply { mkdirs() }
            val out = File(dir, filename)
            FileOutputStream(out).use { stream ->
                download(stream)
            }
            "Saved to ${out.absolutePath}"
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
