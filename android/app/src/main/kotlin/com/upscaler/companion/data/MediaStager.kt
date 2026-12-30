package com.upscaler.companion.data

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.net.Uri
import android.os.Build
import android.provider.OpenableColumns
import com.upscaler.companion.UpscalerApp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import java.io.File
import java.io.FileOutputStream
import java.util.UUID

/**
 * Safely copies shared `content://` URIs into app-private `filesDir/staged/` so the bytes remain
 * readable until the phone connects to home Wi-Fi and uploads them to the Windows PC.
 *
 * When staging `.heic` / `.heif` images:
 * - If the paired PC's cached `/api/v1/health` advertises `"heic_native"`, stages raw bytes unchanged.
 * - Otherwise (legacy server lacking `"heic_native"`), falls back to Android `ImageDecoder` JPEG transcode.
 */
object MediaStager {
    fun isHeicMedia(mime: String?, displayName: String): Boolean {
        val m = mime?.lowercase().orEmpty()
        if (m == "image/heic" || m == "image/heif" || m == "image/heic-sequence" || m == "image/heif-sequence") {
            return true
        }
        val ext = displayName.substringAfterLast('.', "").lowercase()
        return ext == "heic" || ext == "heif"
    }

    fun shouldPassThroughHeic(features: Set<String>): Boolean = AppPrefs.HEIC_NATIVE in features

    /** Folds/strips non-ASCII and control characters so filenames are safe for HTTP headers. */
    fun sanitizeHeaderValue(raw: String): String = ApiClient.sanitizeHeaderValue(raw)

    suspend fun stageUri(
        context: Context,
        uri: Uri,
        mode: IngestMode,
        wish: Wish,
        presetId: String? = null,
        trimStartMs: Long? = null,
        trimEndMs: Long? = null,
    ): PendingIngestEntity = withContext(Dispatchers.IO) {
        val cr = context.contentResolver
        val mime = cr.getType(uri)
        val originalName = resolveDisplayName(context, uri, mime)
        val stagedDir = File(context.filesDir, "staged").apply { mkdirs() }
        val features = (context.applicationContext as? UpscalerApp)?.prefs?.features?.value.orEmpty()
        val transcodeHeic = isHeicMedia(mime, originalName) && !shouldPassThroughHeic(features)

        if (transcodeHeic) {
            val jpgName = originalName.replace(Regex("\\.(heic|heif)$", RegexOption.IGNORE_CASE), "") + ".jpg"
            val jpgFile = File(stagedDir, "${UUID.randomUUID()}.jpg")
            val transcodedBytes = transcodeUriToJpeg(context, uri, jpgFile)
            if (transcodedBytes != null && transcodedBytes > 0L) {
                return@withContext PendingIngestEntity(
                    kind = PendingIngestEntity.KIND_MEDIA,
                    stagedPath = jpgFile.absolutePath,
                    displayName = jpgName,
                    mimeType = "image/jpeg",
                    sizeBytes = transcodedBytes,
                    modeWire = mode.wire,
                    wishStyle = wish.style?.wire,
                    wishSize = wish.size?.wire,
                    presetId = presetId?.trim()?.takeIf { it.isNotEmpty() },
                    trimStartMs = trimStartMs,
                    trimEndMs = trimEndMs,
                )
            }
            runCatching { jpgFile.delete() }
        }

        val safeExt = originalName.substringAfterLast('.', "")
            .filter { it.code in 0x20..0x7E && it.isLetterOrDigit() }
            .take(10)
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
                presetId = presetId?.trim()?.takeIf { it.isNotEmpty() },
                trimStartMs = trimStartMs,
                trimEndMs = trimEndMs,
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
            val features = (context.applicationContext as? UpscalerApp)?.prefs?.features?.value.orEmpty()
            if (isHeicMedia(mime, originalName) && !shouldPassThroughHeic(features)) {
                val jpgFile = File(stagedDir, "ref-${UUID.randomUUID()}.jpg")
                val transcoded = transcodeUriToJpeg(context, uri, jpgFile)
                if (transcoded != null && transcoded > 0L) return@withContext jpgFile
                runCatching { jpgFile.delete() }
            }

            val safeExt = originalName.substringAfterLast('.', "")
                .filter { it.code in 0x20..0x7E && it.isLetterOrDigit() }
                .take(10)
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

    private fun transcodeUriToJpeg(context: Context, uri: Uri, target: File): Long? = runCatching {
        val bitmap: Bitmap = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            val source = ImageDecoder.createSource(context.contentResolver, uri)
            ImageDecoder.decodeBitmap(source) { decoder, _, _ ->
                decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
            }
        } else {
            context.contentResolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it) }
                ?: return null
        }
        try {
            FileOutputStream(target).use { out ->
                if (!bitmap.compress(Bitmap.CompressFormat.JPEG, 95, out)) return null
                out.flush()
            }
            target.length().takeIf { it > 0L }
        } finally {
            bitmap.recycle()
        }
    }.getOrNull()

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
            mime.contains("heic") -> "heic"
            mime.contains("heif") -> "heif"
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
