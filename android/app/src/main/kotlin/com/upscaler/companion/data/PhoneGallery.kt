package com.upscaler.companion.data

import android.Manifest
import android.content.ContentUris
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.ParcelFileDescriptor
import android.provider.MediaStore
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.FileInputStream
import java.io.FileNotFoundException
import java.time.Instant
import java.time.YearMonth
import java.time.ZoneId

/** A picture or video in this phone's gallery. */
data class Shot(
    val id: Long,
    val video: Boolean,
    val name: String,
    val bytes: Long,
    val addedSec: Long,
    val modifiedSec: Long,
    val takenMs: Long?,
    /** Its folder, such as `DCIM/Camera/`. */
    val folder: String,
) {
    /** Changes when the file does. */
    val key: String get() = "$id/$bytes/$modifiedSec"

    /** When it was taken, as well as the phone knows. */
    val atMs: Long get() = takenMs?.takeIf { it > 0 } ?: (modifiedSec * 1000)

    /** The folder on the PC: "2026-12", in the time of this phone. */
    fun month(zone: ZoneId = ZoneId.systemDefault()): String = YearMonth.from(Instant.ofEpochMilli(atMs).atZone(zone)).toString()

    companion object {
        /**
         * What still has to go to the PC, newest first: not what is [known] there, nor what was
         * added before [sinceSec], nor what came from the PC.
         */
        fun toSend(all: List<Shot>, known: Set<String>, sinceSec: Long): List<Shot> = all
            .filter { it.bytes > 0 && it.addedSec >= sinceSec && it.key !in known && !it.fromPc }
            .sortedByDescending { it.addedSec }
    }

    private val fromPc: Boolean get() = folder.trimEnd('/').endsWith("/Officina")
}

/** Reads the phone's gallery for the backup. Nothing here can change or delete anything. */
object PhoneGallery {
    enum class Access { ALL, SOME, NONE }

    /** What Android wants the user asked for. */
    val permissions: List<String> = buildList {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            add(Manifest.permission.READ_MEDIA_IMAGES)
            add(Manifest.permission.READ_MEDIA_VIDEO)
        } else {
            add(Manifest.permission.READ_EXTERNAL_STORAGE)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) add(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED)
        // Without it Android hands out copies that lack the place where they were taken.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) add(Manifest.permission.ACCESS_MEDIA_LOCATION)
    }

    private fun Context.may(permission: String) = checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED

    fun access(context: Context): Access = when {
        Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU -> if (context.may(Manifest.permission.READ_EXTERNAL_STORAGE)) Access.ALL else Access.NONE
        context.may(Manifest.permission.READ_MEDIA_IMAGES) && context.may(Manifest.permission.READ_MEDIA_VIDEO) -> Access.ALL
        context.may(Manifest.permission.READ_MEDIA_IMAGES) || context.may(Manifest.permission.READ_MEDIA_VIDEO) -> Access.SOME
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && context.may(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED) -> Access.SOME
        else -> Access.NONE
    }

    /** Every picture and video that this app may see. */
    suspend fun list(context: Context): List<Shot> = withContext(Dispatchers.IO) {
        if (access(context) == Access.NONE) return@withContext emptyList()
        val hasFolder = Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q
        @Suppress("DEPRECATION") // The path is all there is on Android 8 and 9.
        val folder = if (hasFolder) MediaStore.MediaColumns.RELATIVE_PATH else MediaStore.MediaColumns.DATA
        val columns = arrayOf(
            MediaStore.MediaColumns._ID,
            MediaStore.MediaColumns.DISPLAY_NAME,
            MediaStore.MediaColumns.SIZE,
            MediaStore.MediaColumns.DATE_ADDED,
            MediaStore.MediaColumns.DATE_MODIFIED,
            "datetaken",
            folder,
        )
        buildList {
            for (video in listOf(false, true)) {
                context.contentResolver.query(collection(video), columns, null, null, null)?.use { c ->
                    while (c.moveToNext()) {
                        val where = c.getString(6).orEmpty()
                        add(
                            Shot(
                                id = c.getLong(0),
                                video = video,
                                name = c.getString(1) ?: "${c.getLong(0)}",
                                bytes = c.getLong(2),
                                addedSec = c.getLong(3),
                                modifiedSec = c.getLong(4),
                                takenMs = if (c.isNull(5)) null else c.getLong(5),
                                folder = if (hasFolder) where else where.substringBeforeLast('/', ""),
                            )
                        )
                    }
                }
            }
        }
    }

    private fun collection(video: Boolean): Uri =
        if (video) MediaStore.Video.Media.EXTERNAL_CONTENT_URI else MediaStore.Images.Media.EXTERNAL_CONTENT_URI

    /** Opens the untouched file, with the place where it was taken if this app may know it. */
    fun open(context: Context, shot: Shot): FileInputStream {
        val uri = ContentUris.withAppendedId(collection(shot.video), shot.id)
        val resolver = context.contentResolver
        val original = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && context.may(Manifest.permission.ACCESS_MEDIA_LOCATION)) {
            try {
                resolver.openFileDescriptor(MediaStore.setRequireOriginal(uri), "r")
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                // Some phones refuse that for some files.
                null
            }
        } else {
            null
        }
        val opened = original ?: resolver.openFileDescriptor(uri, "r") ?: throw FileNotFoundException(shot.name)
        return ParcelFileDescriptor.AutoCloseInputStream(opened)
    }
}
