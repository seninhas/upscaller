package com.upscaler.companion.ui

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas as AndroidCanvas
import android.graphics.Color as AndroidColor
import android.graphics.Paint as AndroidPaint
import android.graphics.Path as AndroidPath
import android.graphics.PorterDuff
import android.graphics.PorterDuffXfermode
import android.graphics.drawable.BitmapDrawable
import android.media.ExifInterface
import android.net.Uri
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateCentroid
import androidx.compose.foundation.gestures.calculatePan
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ColorFilter
import androidx.compose.ui.graphics.CompositingStrategy
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.clipRect
import androidx.compose.ui.graphics.drawscope.withTransform
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil.compose.AsyncImage
import coil.imageLoader
import coil.request.ImageRequest
import coil.size.Precision
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileOutputStream
import java.nio.ByteBuffer
import java.util.UUID
import java.util.zip.CRC32
import java.util.zip.Deflater
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * One connected mask brush stroke in normalized `0f..1f` photo coordinates.
 * [radius] is normalized to the photo's longer side (`0.01f..0.12f`).
 */
data class MaskStroke(
    val points: List<Offset>,
    val radius: Float,
    val erase: Boolean,
)

private const val MAX_PACKED_POINTS = 20_000
private const val MASK_MAX_SIDE = 1024
private const val UNDO_CHECKPOINT_INTERVAL = 16
private const val UNDO_RING_SLOTS = 4
private const val LOUPE_MAGNIFICATION = 2.5f

/**
 * Pure-Kotlin 8-bit Grayscale PNG (`colorType = 0`, `bitDepth = 8`) encoder.
 *
 * Writes `PNG_SIG` -> `IHDR` -> `IDAT` (zlib-deflated scanlines with filter byte `0x00`) -> `IEND`
 * with IEEE CRC32 checksums, avoiding Android's `Bitmap.compress(PNG)` which rejects or upconverts
 * `ALPHA_8` bitmaps to 32-bit RGBA.
 */
object GrayscalePngEncoder {
    private val PNG_SIG = byteArrayOf(
        0x89.toByte(), 0x50, 0x4E, 0x47,
        0x0D, 0x0A, 0x1A, 0x0A,
    )
    private val CHUNK_IHDR = byteArrayOf('I'.code.toByte(), 'H'.code.toByte(), 'D'.code.toByte(), 'R'.code.toByte())
    private val CHUNK_IDAT = byteArrayOf('I'.code.toByte(), 'D'.code.toByte(), 'A'.code.toByte(), 'T'.code.toByte())
    private val CHUNK_IEND = byteArrayOf('I'.code.toByte(), 'E'.code.toByte(), 'N'.code.toByte(), 'D'.code.toByte())

    fun encode(width: Int, height: Int, alphaBytes: ByteArray): ByteArray {
        require(width > 0 && height > 0) { "Invalid mask dimensions: ${width}x${height}" }
        require(alphaBytes.size == width * height) {
            "Expected ${width * height} alpha bytes for ${width}x${height}, got ${alphaBytes.size}"
        }

        // Prefix each scanline with PNG filter byte 0x00 (None).
        val stride = width + 1
        val rawScanlines = ByteArray(stride * height)
        for (y in 0 until height) {
            rawScanlines[y * stride] = 0
            System.arraycopy(alphaBytes, y * width, rawScanlines, y * stride + 1, width)
        }

        val compressed = deflateZlib(rawScanlines)

        val ihdr = ByteArrayOutputStream(13).apply {
            DataOutputStream(this).use { dos ->
                dos.writeInt(width)
                dos.writeInt(height)
                dos.writeByte(8) // bitDepth = 8
                dos.writeByte(0) // colorType = 0 (Grayscale)
                dos.writeByte(0) // compression = deflate
                dos.writeByte(0) // filter = adaptive 0
                dos.writeByte(0) // interlace = none
            }
        }.toByteArray()

        val out = ByteArrayOutputStream(PNG_SIG.size + 64 + compressed.size)
        DataOutputStream(out).use { dos ->
            dos.write(PNG_SIG)
            writeChunk(dos, CHUNK_IHDR, ihdr)
            writeChunk(dos, CHUNK_IDAT, compressed)
            writeChunk(dos, CHUNK_IEND, ByteArray(0))
        }
        return out.toByteArray()
    }

    private fun deflateZlib(input: ByteArray): ByteArray {
        val deflater = Deflater(Deflater.DEFAULT_COMPRESSION)
        return try {
            deflater.setInput(input)
            deflater.finish()
            val out = ByteArrayOutputStream(max(256, input.size / 4))
            val buf = ByteArray(16 * 1024)
            while (!deflater.finished()) {
                val n = deflater.deflate(buf)
                if (n > 0) out.write(buf, 0, n) else break
            }
            out.toByteArray()
        } finally {
            deflater.end()
        }
    }

    private fun writeChunk(dos: DataOutputStream, type: ByteArray, data: ByteArray) {
        dos.writeInt(data.size)
        dos.write(type)
        if (data.isNotEmpty()) dos.write(data)
        val crc = CRC32()
        crc.update(type)
        if (data.isNotEmpty()) crc.update(data)
        dos.writeInt(crc.value.toInt())
    }
}

/** Computes `<= 1024px` mask bitmap dimensions preserving the photo's EXIF aspect ratio. */
internal fun computeMaskDimensions(width: Int, height: Int, maxSide: Int = MASK_MAX_SIDE): IntSize {
    val safeW = width.coerceAtLeast(1)
    val safeH = height.coerceAtLeast(1)
    return when {
        max(safeW, safeH) <= maxSide -> IntSize(safeW, safeH)
        safeW >= safeH -> IntSize(maxSide, (safeH.toFloat() * maxSide / safeW).roundToInt().coerceAtLeast(1))
        else -> IntSize((safeW.toFloat() * maxSide / safeH).roundToInt().coerceAtLeast(1), maxSide)
    }
}

/** Strokes as plain numbers, so that Android can keep them when it closes the screen: radius, erase, then x and y of each point. */
fun packStrokes(strokes: List<MaskStroke>): ArrayList<FloatArray> {
    val totalPoints = strokes.sumOf { it.points.size }
    var prepared = if (totalPoints <= MAX_PACKED_POINTS) {
        strokes
    } else {
        // Downsample dense strokes evenly (preserving start and end points) so saved state fits Android's Binder limit.
        val step = ((totalPoints + MAX_PACKED_POINTS - 1) / MAX_PACKED_POINTS).coerceAtLeast(2)
        strokes.map { s ->
            if (s.points.size <= 2) {
                s
            } else {
                val kept = ArrayList<Offset>(s.points.size / step + 2)
                var idx = 0
                while (idx < s.points.lastIndex) {
                    kept.add(s.points[idx])
                    idx += step
                }
                kept.add(s.points.last())
                s.copy(points = kept)
            }
        }
    }
    if (prepared.sumOf { it.points.size } > MAX_PACKED_POINTS) {
        // If thousands of tiny strokes still exceed the cap, retain the most recent strokes that fit.
        val bounded = ArrayList<MaskStroke>()
        var count = 0
        for (s in prepared.asReversed()) {
            if (count + s.points.size > MAX_PACKED_POINTS) break
            bounded.add(s)
            count += s.points.size
        }
        prepared = bounded.asReversed()
    }
    return prepared.mapTo(ArrayList()) { s ->
        FloatArray(2 + s.points.size * 2) { i ->
            when (i) {
                0 -> s.radius
                1 -> if (s.erase) 1f else 0f
                else -> s.points[i / 2 - 1].let { if (i % 2 == 0) it.x else it.y }
            }
        }
    }
}

fun unpackStrokes(packed: List<FloatArray>): List<MaskStroke> = packed.map { n ->
    MaskStroke(points = List(n.size / 2 - 1) { Offset(n[it * 2 + 2], n[it * 2 + 3]) }, radius = n[0], erase = n[1] != 0f)
}

/**
 * Mutable `ALPHA_8` (`1 B/px`) offscreen mask rasterizer with a 4-slot pre-allocated `ByteBuffer`
 * undo ring snapshotting every 16 committed strokes for O(1) 120 Hz live painting and `< 1.5 ms` undo.
 */
private class BakedMaskEngine(val width: Int, val height: Int) {
    val bitmap: Bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ALPHA_8)
    val imageBitmap: ImageBitmap = bitmap.asImageBitmap()
    private val canvas = AndroidCanvas(bitmap)
    private val paintPaint = AndroidPaint(AndroidPaint.ANTI_ALIAS_FLAG).apply {
        color = AndroidColor.WHITE
        strokeCap = AndroidPaint.Cap.ROUND
        strokeJoin = AndroidPaint.Join.ROUND
        xfermode = PorterDuffXfermode(PorterDuff.Mode.SRC_OVER)
    }
    private val erasePaint = AndroidPaint(AndroidPaint.ANTI_ALIAS_FLAG).apply {
        color = AndroidColor.TRANSPARENT
        strokeCap = AndroidPaint.Cap.ROUND
        strokeJoin = AndroidPaint.Join.ROUND
        xfermode = PorterDuffXfermode(PorterDuff.Mode.CLEAR)
    }
    private val ringBuffers = Array(UNDO_RING_SLOTS) { ByteBuffer.allocate(bitmap.byteCount) }
    private val ringStrokeCounts = IntArray(UNDO_RING_SLOTS) { -1 }
    private var baseAlphaBytes: ByteArray? = null

    val hasBaseMask: Boolean get() = baseAlphaBytes != null

    fun copyBaseAlphaBytes(): ByteArray? = baseAlphaBytes?.copyOf()

    fun clearAll() {
        baseAlphaBytes = null
        ringStrokeCounts.fill(-1)
        bitmap.eraseColor(0)
    }

    fun loadBaseMask(alphaBytes: ByteArray) {
        require(alphaBytes.size == width * height)
        baseAlphaBytes = alphaBytes.copyOf()
        ringStrokeCounts.fill(-1)
        val buf = ByteBuffer.wrap(alphaBytes)
        buf.rewind()
        bitmap.copyPixelsFromBuffer(buf)
    }

    fun restoreFromSnapshot(baseAlpha: ByteArray?, strokes: List<MaskStroke>) {
        if (baseAlpha != null && baseAlpha.size == width * height) {
            loadBaseMask(baseAlpha)
        } else {
            clearAll()
        }
        strokes.forEachIndexed { idx, s ->
            rasterizeStroke(s)
            val count = idx + 1
            if (count % UNDO_CHECKPOINT_INTERVAL == 0) {
                saveCheckpoint(count)
            }
        }
    }

    fun bakeInitial(strokes: List<MaskStroke>) {
        bitmap.eraseColor(0)
        ringStrokeCounts.fill(-1)
        strokes.forEachIndexed { idx, s ->
            rasterizeStroke(s)
            val count = idx + 1
            if (count % UNDO_CHECKPOINT_INTERVAL == 0) {
                saveCheckpoint(count)
            }
        }
    }

    fun commitStroke(stroke: MaskStroke, newStrokeCount: Int) {
        rasterizeStroke(stroke)
        if (newStrokeCount > 0 && newStrokeCount % UNDO_CHECKPOINT_INTERVAL == 0) {
            saveCheckpoint(newStrokeCount)
        }
    }

    /** Restores nearest 16-stroke checkpoint from the 4-slot ByteBuffer ring and replays 0..15 strokes. */
    fun rebuildForUndo(remainingStrokes: List<MaskStroke>) {
        val target = remainingStrokes.size
        var bestSlot = -1
        var bestCount = -1
        for (i in 0 until UNDO_RING_SLOTS) {
            val c = ringStrokeCounts[i]
            if (c > target) {
                ringStrokeCounts[i] = -1
            } else if (c in 1..target && c > bestCount) {
                bestCount = c
                bestSlot = i
            }
        }
        val replayStart = if (bestSlot >= 0) {
            val buf = ringBuffers[bestSlot]
            buf.rewind()
            bitmap.copyPixelsFromBuffer(buf)
            bestCount
        } else {
            val base = baseAlphaBytes
            if (base != null) {
                val buf = ByteBuffer.wrap(base)
                buf.rewind()
                bitmap.copyPixelsFromBuffer(buf)
            } else {
                bitmap.eraseColor(0)
            }
            0
        }
        for (i in replayStart until target) {
            rasterizeStroke(remainingStrokes[i])
        }
    }

    fun extractAlphaBytes(): ByteArray {
        val bytes = ByteArray(width * height)
        val buf = ByteBuffer.wrap(bytes)
        bitmap.copyPixelsToBuffer(buf)
        return bytes
    }

    fun recycle() {
        if (!bitmap.isRecycled) bitmap.recycle()
    }

    private fun saveCheckpoint(strokeCount: Int) {
        val slot = ((strokeCount / UNDO_CHECKPOINT_INTERVAL) - 1) % UNDO_RING_SLOTS
        val buf = ringBuffers[slot]
        buf.rewind()
        bitmap.copyPixelsToBuffer(buf)
        ringStrokeCounts[slot] = strokeCount
    }

    private fun rasterizeStroke(stroke: MaskStroke) {
        if (stroke.points.isEmpty()) return
        val paint = if (stroke.erase) erasePaint else paintPaint
        val longSide = max(width, height).toFloat()
        val strokePx = (stroke.radius * longSide * 2f).coerceAtLeast(2f)
        if (stroke.points.size == 1) {
            val p = stroke.points[0]
            paint.style = AndroidPaint.Style.FILL
            canvas.drawCircle(p.x * width, p.y * height, strokePx / 2f, paint)
        } else {
            paint.style = AndroidPaint.Style.STROKE
            paint.strokeWidth = strokePx
            val path = AndroidPath()
            val first = stroke.points[0]
            path.moveTo(first.x * width, first.y * height)
            for (i in 1 until stroke.points.size) {
                val prev = stroke.points[i - 1]
                val cur = stroke.points[i]
                val px = prev.x * width
                val py = prev.y * height
                val cx = cur.x * width
                val cy = cur.y * height
                path.quadTo(px, py, (px + cx) / 2f, (py + cy) / 2f)
            }
            val last = stroke.points.last()
            path.lineTo(last.x * width, last.y * height)
            canvas.drawPath(path, paint)
        }
    }
}

/**
 * Encodes [alphaBytes] (`ALPHA_8` grayscale mask) via pure-Kotlin [GrayscalePngEncoder]
 * (`colorType = 0, bitDepth = 8`) and stages it into `filesDir/staged/mask-<uuid>.png`.
 */
fun writeMaskPng(context: Context, width: Int, height: Int, alphaBytes: ByteArray): File {
    val pngBytes = GrayscalePngEncoder.encode(width, height, alphaBytes)
    val stagedDir = File(context.filesDir, "staged").apply { mkdirs() }
    val outFile = File(stagedDir, "mask-${UUID.randomUUID()}.png")
    FileOutputStream(outFile).use { stream ->
        stream.write(pngBytes)
        stream.flush()
    }
    return outFile
}

/**
 * Rasterizes [strokes] onto an `ALPHA_8` bitmap (<= 1024px long side) and encodes an 8-bit
 * Grayscale PNG (`colorType = 0, bitDepth = 8`) via [GrayscalePngEncoder] into `filesDir/staged/`.
 */
fun renderMaskPng(context: Context, width: Int, height: Int, strokes: List<MaskStroke>): File {
    val dims = computeMaskDimensions(width, height)
    val engine = BakedMaskEngine(dims.width, dims.height)
    return try {
        engine.bakeInitial(strokes)
        writeMaskPng(context, dims.width, dims.height, engine.extractAlphaBytes())
    } finally {
        engine.recycle()
    }
}

private fun decodeSamMaskToAlphaBytes(pngBytes: ByteArray, targetW: Int, targetH: Int): ByteArray? {
    val decoded = BitmapFactory.decodeByteArray(pngBytes, 0, pngBytes.size) ?: return null
    val sized = if (decoded.width == targetW && decoded.height == targetH) {
        decoded
    } else {
        Bitmap.createScaledBitmap(decoded, targetW, targetH, true).also {
            if (it !== decoded) decoded.recycle()
        }
    }
    return try {
        val pixels = IntArray(targetW * targetH)
        sized.getPixels(pixels, 0, targetW, 0, 0, targetW, targetH)
        ByteArray(pixels.size) { i ->
            val argb = pixels[i]
            val a = (argb ushr 24) and 0xFF
            val r = (argb ushr 16) and 0xFF
            val g = (argb ushr 8) and 0xFF
            val b = argb and 0xFF
            val lum = (r * 77 + g * 150 + b * 29) shr 8
            ((lum * a) / 255).coerceIn(0, 255).toByte()
        }
    } finally {
        if (!sized.isRecycled) sized.recycle()
    }
}

private suspend fun encodePreviewJpeg(context: Context, uri: Uri, maxSide: Int = MASK_MAX_SIDE): ByteArray? =
    withContext(Dispatchers.IO) {
        runCatching {
            val req = ImageRequest.Builder(context)
                .data(uri)
                .size(maxSide, maxSide)
                .precision(Precision.INEXACT)
                .allowHardware(false)
                .build()
            val bmp = (context.imageLoader.execute(req).drawable as? BitmapDrawable)?.bitmap ?: return@runCatching null
            ByteArrayOutputStream().use { out ->
                bmp.compress(Bitmap.CompressFormat.JPEG, 85, out)
                out.toByteArray()
            }
        }.getOrNull()
    }

private suspend fun loadPreviewBitmap(context: Context, uri: Uri, maxSide: Int = MASK_MAX_SIDE): ImageBitmap? =
    withContext(Dispatchers.IO) {
        runCatching {
            val req = ImageRequest.Builder(context)
                .data(uri)
                .size(maxSide, maxSide)
                .precision(Precision.INEXACT)
                .allowHardware(false)
                .build()
            (context.imageLoader.execute(req).drawable as? BitmapDrawable)?.bitmap?.asImageBitmap()
        }.getOrNull()
    }

@SuppressLint("ExifInterface")
private suspend fun decodePhotoBounds(context: Context, uri: Uri): IntSize = withContext(Dispatchers.IO) {
    val opts = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    runCatching {
        context.contentResolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it, null, opts) }
    }
    val orientation = runCatching {
        context.contentResolver.openInputStream(uri)?.use {
            ExifInterface(it).getAttributeInt(ExifInterface.TAG_ORIENTATION, ExifInterface.ORIENTATION_NORMAL)
        }
    }.getOrNull() ?: ExifInterface.ORIENTATION_NORMAL

    val w = opts.outWidth.takeIf { it > 0 } ?: 1024
    val h = opts.outHeight.takeIf { it > 0 } ?: 1024
    if (orientation >= ExifInterface.ORIENTATION_TRANSPOSE) IntSize(h, w) else IntSize(w, h)
}

private class ClearedMaskSnapshot(
    val strokes: List<MaskStroke>,
    val baseAlpha: ByteArray?,
)

private val MaskStrokeListSaver = Saver<List<MaskStroke>, ArrayList<FloatArray>>(
    save = { packStrokes(it) },
    restore = { unpackStrokes(it) },
)

/**
 * Paints the part of a photo to change using an O(1) 120 Hz `ALPHA_8` offscreen mask bitmap,
 * 4-slot `ByteBuffer` undo ring, `2.5x` quadrant-hopping magnifier loupe, pure-Kotlin 8-bit
 * grayscale PNG export, and contextual SAM 3.1 `AUTO-SELECT` tap-to-mask.
 */
@Composable
fun MaskBrushScreen(
    photoUri: Uri,
    initialStrokes: List<MaskStroke> = emptyList(),
    onDismiss: () -> Unit,
    onApply: (File, List<MaskStroke>) -> Unit,
    app: UpscalerApp? = null,
    sourceWorkId: String? = null,
    online: Boolean = false,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val features by (app?.prefs?.features?.collectAsState() ?: remember { mutableStateOf(emptySet()) })
    val supportsSamMask = app != null && online && AppPrefs.SAM_MASK in features

    var photoSize by remember(photoUri) { mutableStateOf<IntSize?>(null) }
    var previewImage by remember(photoUri) { mutableStateOf<ImageBitmap?>(null) }
    var strokes by rememberSaveable(photoUri, stateSaver = MaskStrokeListSaver) { mutableStateOf(initialStrokes) }
    var activeStroke by remember(photoUri) { mutableStateOf<MaskStroke?>(null) }
    var eraseMode by rememberSaveable(photoUri) { mutableStateOf(false) }
    var autoSelectMode by rememberSaveable(photoUri) { mutableStateOf(false) }
    var autoSelectBusy by remember { mutableStateOf(false) }
    var brushRadius by rememberSaveable(photoUri) { mutableFloatStateOf(0.045f) }
    var zoom by remember(photoUri) { mutableFloatStateOf(1f) }
    var pan by remember(photoUri) { mutableStateOf(Offset.Zero) }
    var saving by remember { mutableStateOf(false) }
    var bakeGeneration by remember(photoUri) { mutableIntStateOf(0) }
    var hasSamBase by remember(photoUri) { mutableStateOf(false) }
    var clearedUndoSnapshot by remember(photoUri) { mutableStateOf<ClearedMaskSnapshot?>(null) }

    // Active 1-finger touch tracking for the 2.5x quadrant-hopping magnifier loupe.
    var activeTouchNorm by remember(photoUri) { mutableStateOf<Offset?>(null) }
    var activeTouchBoxPos by remember(photoUri) { mutableStateOf<Offset?>(null) }

    val latestErase by rememberUpdatedState(eraseMode)
    val latestAutoSelect by rememberUpdatedState(autoSelectMode)
    val latestAutoSelectBusy by rememberUpdatedState(autoSelectBusy)
    val latestBrushRadius by rememberUpdatedState(brushRadius)
    val latestZoom by rememberUpdatedState(zoom)
    val latestPan by rememberUpdatedState(pan)

    LaunchedEffect(photoUri) {
        photoSize = decodePhotoBounds(context, photoUri)
        previewImage = loadPreviewBitmap(context, photoUri)
    }

    LaunchedEffect(supportsSamMask) {
        if (!supportsSamMask) autoSelectMode = false
    }

    val maskDims = remember(photoSize) {
        photoSize?.let { computeMaskDimensions(it.width, it.height) }
    }
    val engine = remember(photoUri, maskDims) {
        maskDims?.let { dims ->
            BakedMaskEngine(dims.width, dims.height).apply {
                if (strokes.isNotEmpty()) {
                    bakeInitial(strokes)
                    bakeGeneration++
                }
            }
        }
    }

    DisposableEffect(engine) {
        onDispose { engine?.recycle() }
    }

    fun commitFinishedStroke(stroke: MaskStroke) {
        clearedUndoSnapshot = null
        val next = strokes + stroke
        strokes = next
        engine?.commitStroke(stroke, next.size)
        bakeGeneration++
    }

    fun performUndo() {
        val currentEngine = engine ?: return
        if (strokes.isNotEmpty()) {
            val remaining = strokes.dropLast(1)
            strokes = remaining
            currentEngine.rebuildForUndo(remaining)
            bakeGeneration++
        } else if (hasSamBase) {
            currentEngine.clearAll()
            hasSamBase = false
            bakeGeneration++
        } else {
            val snap = clearedUndoSnapshot ?: return
            clearedUndoSnapshot = null
            currentEngine.restoreFromSnapshot(snap.baseAlpha, snap.strokes)
            strokes = snap.strokes
            hasSamBase = snap.baseAlpha != null
            bakeGeneration++
        }
    }

    fun performClear() {
        if (strokes.isNotEmpty() || hasSamBase) {
            clearedUndoSnapshot = ClearedMaskSnapshot(
                strokes = strokes.toList(),
                baseAlpha = engine?.copyBaseAlphaBytes(),
            )
        }
        strokes = emptyList()
        activeStroke = null
        hasSamBase = false
        engine?.clearAll()
        bakeGeneration++
    }

    fun triggerAutoSelect(normPos: Offset) {
        val activeApp = app ?: return
        val currentEngine = engine ?: return
        if (autoSelectBusy || saving) return
        val nx = normPos.x.coerceIn(0f, 1f)
        val ny = normPos.y.coerceIn(0f, 1f)
        autoSelectBusy = true
        scope.launch {
            try {
                val cfg = activeApp.vault.current()
                val previewJpeg = if (sourceWorkId.isNullOrBlank()) {
                    encodePreviewJpeg(context, photoUri, MASK_MAX_SIDE)
                        ?: error("Could not encode preview for auto-select")
                } else {
                    null
                }
                val pngBytes = activeApp.api.autoMask(
                    cfg = cfg,
                    x = nx,
                    y = ny,
                    sourceWorkId = sourceWorkId,
                    previewJpeg = previewJpeg,
                )
                val alpha = withContext(Dispatchers.Default) {
                    decodeSamMaskToAlphaBytes(pngBytes, currentEngine.width, currentEngine.height)
                } ?: error("Could not decode auto-select mask")
                currentEngine.loadBaseMask(alpha)
                clearedUndoSnapshot = null
                strokes = emptyList()
                hasSamBase = true
                bakeGeneration++
                autoSelectMode = false
                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
            } catch (e: CancellationException) {
                throw e
            } catch (e: ApiClient.PcException) {
                val msg = if (e.code == 409) {
                    "PC GPU is busy — try again in a moment"
                } else {
                    e.message ?: "Auto-select failed"
                }
                Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
            } catch (e: Exception) {
                Toast.makeText(context, e.message ?: "Auto-select failed", Toast.LENGTH_SHORT).show()
            } finally {
                autoSelectBusy = false
            }
        }
    }

    val hasMaskContent = strokes.isNotEmpty() || hasSamBase
    val canUndo = hasMaskContent || clearedUndoSnapshot != null

    BackHandler { if (!saving && !autoSelectBusy) onDismiss() }

    Surface(
        modifier = Modifier.fillMaxSize(),
        color = UpscalerColors.Bg,
    ) {
        Column(Modifier.fillMaxSize()) {
            // Top industrial header bar
            Surface(color = UpscalerColors.Panel) {
                Column(Modifier.fillMaxWidth().statusBarsPadding()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(52.dp)
                            .padding(horizontal = 12.dp),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text(
                                text = "PAINT EDIT MASK",
                                color = UpscalerColors.Text,
                                fontFamily = FontFamily.Monospace,
                                fontWeight = FontWeight.Bold,
                                fontSize = 13.sp,
                                letterSpacing = 0.6.sp,
                            )
                            Text(
                                text = if (autoSelectMode) {
                                    "TAP SUBJECT FOR SAM 3.1 AUTO-MASK"
                                } else {
                                    "1 FINGER PAINT · 2 FINGERS ZOOM/PAN"
                                },
                                color = if (autoSelectMode) UpscalerColors.Accent else UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 9.sp,
                                letterSpacing = 0.4.sp,
                            )
                        }
                        if (zoom > 1.05f) {
                            CompactActionButton(
                                label = "1×",
                                accent = false,
                                enabled = !saving && !autoSelectBusy,
                                onClick = {
                                    zoom = 1f
                                    pan = Offset.Zero
                                },
                            )
                        }
                        CompactActionButton(
                            label = "UNDO",
                            accent = false,
                            enabled = !saving && !autoSelectBusy && canUndo,
                            onClick = { performUndo() },
                        )
                        CompactActionButton(
                            label = "CLEAR",
                            accent = false,
                            enabled = !saving && !autoSelectBusy && hasMaskContent,
                            onClick = { performClear() },
                        )
                    }
                    HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
                }
            }

            // Centered interactive photo + O(1) ALPHA_8 Signal Red mask canvas + 2.5x Loupe
            BoxWithConstraints(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f)
                    .background(UpscalerColors.Bg)
                    .clipToBounds(),
                contentAlignment = Alignment.Center,
            ) {
                val resolvedSize = photoSize
                val currentEngine = engine
                if (resolvedSize == null || currentEngine == null) {
                    CircularProgressIndicator(color = UpscalerColors.Accent)
                } else {
                    val boxW = constraints.maxWidth.toFloat().coerceAtLeast(1f)
                    val boxH = constraints.maxHeight.toFloat().coerceAtLeast(1f)
                    val photoW = resolvedSize.width.toFloat().coerceAtLeast(1f)
                    val photoH = resolvedSize.height.toFloat().coerceAtLeast(1f)
                    val fitScale = min(boxW / photoW, boxH / photoH)
                    val fittedW = photoW * fitScale
                    val fittedH = photoH * fitScale
                    val fittedLeft = (boxW - fittedW) / 2f
                    val fittedTop = (boxH - fittedH) / 2f
                    val boxCenter = Offset(boxW / 2f, boxH / 2f)

                    fun toNormalizedPhoto(screenPos: Offset): Offset {
                        val z = latestZoom.coerceAtLeast(1f)
                        val p = latestPan
                        val unzoomed = (screenPos - boxCenter - p) / z + boxCenter
                        return Offset(
                            x = (unzoomed.x - fittedLeft) / fittedW,
                            y = (unzoomed.y - fittedTop) / fittedH,
                        )
                    }

                    fun clampPan(rawPan: Offset, targetZoom: Float): Offset {
                        if (targetZoom <= 1.01f) return Offset.Zero
                        val maxX = max(0f, (fittedW * targetZoom - boxW) / 2f + boxW * 0.25f)
                        val maxY = max(0f, (fittedH * targetZoom - boxH) / 2f + boxH * 0.25f)
                        return Offset(
                            x = rawPan.x.coerceIn(-maxX, maxX),
                            y = rawPan.y.coerceIn(-maxY, maxY),
                        )
                    }

                    Box(
                        modifier = Modifier
                            .fillMaxSize()
                            .pointerInput(resolvedSize, boxW, boxH, currentEngine) {
                                awaitEachGesture {
                                    val firstDown = awaitFirstDown(requireUnconsumed = false)
                                    val startScreen = firstDown.position
                                    val startNorm = toNormalizedPhoto(startScreen)
                                    var isTransforming = false
                                    var points: MutableList<Offset>? = null
                                    if (!latestAutoSelect && !latestAutoSelectBusy) {
                                        activeTouchNorm = startNorm
                                        activeTouchBoxPos = startScreen
                                    }

                                    while (true) {
                                        val event = awaitPointerEvent()
                                        val pressed = event.changes.filter { it.pressed }

                                        if (pressed.size >= 2) {
                                            val currentPoints = points
                                            if (!latestAutoSelect && currentPoints != null && currentPoints.size >= 6) {
                                                commitFinishedStroke(
                                                    MaskStroke(
                                                        points = currentPoints.toList(),
                                                        radius = latestBrushRadius,
                                                        erase = latestErase,
                                                    )
                                                )
                                            }
                                            points = null
                                            activeStroke = null
                                            activeTouchNorm = null
                                            activeTouchBoxPos = null
                                            isTransforming = true

                                            val zoomChange = event.calculateZoom()
                                            val panChange = event.calculatePan()
                                            val centroid = event.calculateCentroid(useCurrent = true)
                                            val oldZoom = latestZoom
                                            val newZoom = (oldZoom * zoomChange).coerceIn(1f, 5f)
                                            val centroidFromCenter = centroid - boxCenter
                                            val newPan = if (newZoom <= 1.01f) {
                                                Offset.Zero
                                            } else {
                                                val scaleRatio = newZoom / oldZoom
                                                val anchored = centroidFromCenter - (centroidFromCenter - latestPan) * scaleRatio + panChange
                                                clampPan(anchored, newZoom)
                                            }
                                            zoom = newZoom
                                            pan = newPan
                                            event.changes.forEach { it.consume() }
                                        } else if (pressed.size == 1 && !isTransforming) {
                                            val change = pressed[0]
                                            if (latestAutoSelect) {
                                                change.consume()
                                            } else {
                                                val curNorm = toNormalizedPhoto(change.position)
                                                activeTouchNorm = curNorm
                                                activeTouchBoxPos = change.position
                                                val list = points
                                                if (list == null) {
                                                    if (hypot(change.position.x - startScreen.x, change.position.y - startScreen.y) > 4f) {
                                                        val created = mutableListOf(startNorm, curNorm)
                                                        points = created
                                                        activeStroke = MaskStroke(created.toList(), latestBrushRadius, latestErase)
                                                    }
                                                } else {
                                                    val prev = list.last()
                                                    if (hypot(curNorm.x - prev.x, curNorm.y - prev.y) > 0.002f) {
                                                        list.add(curNorm)
                                                        activeStroke = MaskStroke(list.toList(), latestBrushRadius, latestErase)
                                                    }
                                                }
                                                change.consume()
                                            }
                                        } else if (pressed.isEmpty()) {
                                            if (!isTransforming) {
                                                if (latestAutoSelect) {
                                                    if (startNorm.x in 0f..1f && startNorm.y in 0f..1f) {
                                                        triggerAutoSelect(startNorm)
                                                    }
                                                } else {
                                                    val finished = points
                                                    if (finished != null && finished.isNotEmpty()) {
                                                        commitFinishedStroke(
                                                            MaskStroke(
                                                                points = finished.toList(),
                                                                radius = latestBrushRadius,
                                                                erase = latestErase,
                                                            )
                                                        )
                                                    } else if (startNorm.x in 0f..1f && startNorm.y in 0f..1f) {
                                                        commitFinishedStroke(
                                                            MaskStroke(
                                                                points = listOf(startNorm),
                                                                radius = latestBrushRadius,
                                                                erase = latestErase,
                                                            )
                                                        )
                                                    }
                                                }
                                            }
                                            activeStroke = null
                                            activeTouchNorm = null
                                            activeTouchBoxPos = null
                                            break
                                        }
                                    }
                                }
                            },
                        contentAlignment = Alignment.Center,
                    ) {
                        val fittedWidthDp = with(density) { fittedW.toDp() }
                        val fittedHeightDp = with(density) { fittedH.toDp() }

                        Box(
                            modifier = Modifier
                                .size(width = fittedWidthDp, height = fittedHeightDp)
                                .graphicsLayer(
                                    scaleX = zoom,
                                    scaleY = zoom,
                                    translationX = pan.x,
                                    translationY = pan.y,
                                )
                                .border(1.dp, UpscalerColors.Border),
                        ) {
                            AsyncImage(
                                model = photoUri,
                                contentDescription = "Photo to mask",
                                contentScale = ContentScale.FillBounds,
                                modifier = Modifier.fillMaxSize(),
                            )
                            // O(1) Offscreen layer (0x88 alpha): draws baked ALPHA_8 mask tinted Signal Red
                            // plus ONLY the single live activeStroke for steady 120 Hz performance.
                            Canvas(
                                modifier = Modifier
                                    .fillMaxSize()
                                    .graphicsLayer(
                                        alpha = 0x88 / 255f,
                                        compositingStrategy = CompositingStrategy.Offscreen,
                                    ),
                            ) {
                                val gen = bakeGeneration
                                if (gen >= 0) {
                                    drawImage(
                                        image = currentEngine.imageBitmap,
                                        dstOffset = IntOffset.Zero,
                                        dstSize = IntSize(
                                            size.width.roundToInt().coerceAtLeast(1),
                                            size.height.roundToInt().coerceAtLeast(1),
                                        ),
                                        colorFilter = ColorFilter.tint(UpscalerColors.Accent),
                                    )
                                }
                                activeStroke?.let { drawMaskStroke(it) }
                            }
                        }

                        // 2.5x quadrant-hopping magnifier loupe during active 1-finger PAINT/ERASE touch.
                        val loupeNorm = activeTouchNorm
                        val loupeTouchBox = activeTouchBoxPos
                        val loupePhoto = previewImage
                        if (loupeNorm != null && loupeTouchBox != null && loupePhoto != null && !autoSelectMode) {
                            val inTopLeft35 = loupeTouchBox.x < boxW * 0.35f && loupeTouchBox.y < boxH * 0.35f
                            val loupeAlign = if (inTopLeft35) Alignment.TopEnd else Alignment.TopStart
                            Box(
                                modifier = Modifier
                                    .align(loupeAlign)
                                    .padding(10.dp)
                                    .size(116.dp)
                                    .clip(UpscalerRadii.Sharp)
                                    .background(UpscalerColors.Panel)
                                    .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp),
                            ) {
                                val totalScale = zoom * LOUPE_MAGNIFICATION
                                val drawW = fittedW * totalScale
                                val drawH = fittedH * totalScale
                                val dst = IntSize(
                                    drawW.roundToInt().coerceAtLeast(1),
                                    drawH.roundToInt().coerceAtLeast(1),
                                )
                                // Layer 1: zoomed base photo
                                Canvas(Modifier.fillMaxSize()) {
                                    val originX = size.width / 2f - loupeNorm.x * drawW
                                    val originY = size.height / 2f - loupeNorm.y * drawH
                                    clipRect {
                                        withTransform({
                                            translate(left = originX, top = originY)
                                        }) {
                                            drawImage(image = loupePhoto, dstOffset = IntOffset.Zero, dstSize = dst)
                                        }
                                    }
                                }
                                // Layer 2: offscreen mask + live activeStroke (supports live PAINT & ERASE preview!)
                                Canvas(
                                    modifier = Modifier
                                        .fillMaxSize()
                                        .graphicsLayer(
                                            alpha = 0x88 / 255f,
                                            compositingStrategy = CompositingStrategy.Offscreen,
                                        ),
                                ) {
                                    val gen = bakeGeneration
                                    val originX = size.width / 2f - loupeNorm.x * drawW
                                    val originY = size.height / 2f - loupeNorm.y * drawH
                                    clipRect {
                                        withTransform({
                                            translate(left = originX, top = originY)
                                        }) {
                                            if (gen >= 0) {
                                                drawImage(
                                                    image = currentEngine.imageBitmap,
                                                    dstOffset = IntOffset.Zero,
                                                    dstSize = dst,
                                                    colorFilter = ColorFilter.tint(UpscalerColors.Accent),
                                                )
                                            }
                                            activeStroke?.let { drawMaskStroke(it, drawW, drawH) }
                                        }
                                    }
                                }
                                // Layer 3: crisp brush radius reticle + center crosshair dot
                                Canvas(Modifier.fillMaxSize()) {
                                    val cx = size.width / 2f
                                    val cy = size.height / 2f
                                    val reticleRadius = (brushRadius * max(drawW, drawH)).coerceAtLeast(3f)
                                    clipRect {
                                        drawCircle(
                                            color = if (eraseMode) UpscalerColors.Warn else UpscalerColors.Text,
                                            radius = reticleRadius,
                                            center = Offset(cx, cy),
                                            style = Stroke(width = 1.5.dp.toPx()),
                                        )
                                        drawCircle(
                                            color = UpscalerColors.Accent,
                                            radius = 2.dp.toPx(),
                                            center = Offset(cx, cy),
                                        )
                                    }
                                }
                            }
                        }

                        if (autoSelectBusy) {
                            Box(
                                modifier = Modifier
                                    .clip(UpscalerRadii.Sharp)
                                    .background(UpscalerColors.Panel.copy(alpha = 0.92f))
                                    .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                                    .padding(horizontal = 14.dp, vertical = 10.dp),
                            ) {
                                Row(
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    CircularProgressIndicator(
                                        modifier = Modifier.size(16.dp),
                                        strokeWidth = 2.dp,
                                        color = UpscalerColors.Accent,
                                    )
                                    Text(
                                        text = "SAM 3.1 MASKING…",
                                        color = UpscalerColors.Text,
                                        fontFamily = FontFamily.Monospace,
                                        fontWeight = FontWeight.Bold,
                                        fontSize = 11.sp,
                                    )
                                }
                            }
                        }
                    }
                }
            }

            // Bottom compact industrial toolbar
            Surface(color = UpscalerColors.Panel) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .navigationBarsPadding(),
                ) {
                    HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 12.dp, vertical = 10.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        // Row 1: PAINT | ERASE segmented toggle + contextual SAM 3.1 AUTO-SELECT
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Segments(
                                all = listOf(false to "PAINT", true to "ERASE"),
                                selected = eraseMode,
                                modifier = Modifier.weight(1f),
                                onSelect = {
                                    eraseMode = it
                                    autoSelectMode = false
                                },
                            )
                            if (supportsSamMask) {
                                CompactActionButton(
                                    label = if (autoSelectMode) "AUTO-SELECT · ON" else "AUTO-SELECT",
                                    accent = autoSelectMode,
                                    enabled = !saving && !autoSelectBusy,
                                    onClick = {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        autoSelectMode = !autoSelectMode
                                    },
                                )
                            }
                        }

                        // Row 2: Brush size preview dot + full-width brush-size slider
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Box(
                                modifier = Modifier
                                    .size(36.dp)
                                    .clip(UpscalerRadii.Sharp)
                                    .background(UpscalerColors.Bg)
                                    .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp),
                                contentAlignment = Alignment.Center,
                            ) {
                                val dotDp = (6f + ((brushRadius - 0.01f) / 0.11f) * 18f).dp
                                Box(
                                    modifier = Modifier
                                        .size(dotDp)
                                        .clip(CircleShape)
                                        .background(if (eraseMode) UpscalerColors.Weak else UpscalerColors.Accent),
                                )
                            }
                            Slider(
                                value = brushRadius,
                                onValueChange = { brushRadius = it },
                                valueRange = 0.01f..0.12f,
                                enabled = !saving && !autoSelectBusy,
                                colors = SliderDefaults.colors(
                                    thumbColor = UpscalerColors.Accent,
                                    activeTrackColor = UpscalerColors.Accent,
                                    inactiveTrackColor = UpscalerColors.Divider,
                                ),
                                modifier = Modifier.weight(1f),
                            )
                        }

                        // Cancel + Signal Red Apply Mask buttons
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            Button(
                                onClick = onDismiss,
                                enabled = !saving && !autoSelectBusy,
                                shape = UpscalerRadii.Sharp,
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = UpscalerColors.SurfaceAlt,
                                    contentColor = UpscalerColors.Text,
                                ),
                                modifier = Modifier
                                    .weight(1f)
                                    .height(42.dp)
                                    .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp),
                            ) {
                                Text(
                                    text = "CANCEL",
                                    fontFamily = FontFamily.Monospace,
                                    fontWeight = FontWeight.Bold,
                                    fontSize = 12.sp,
                                )
                            }
                            Button(
                                onClick = {
                                    val currentEngine = engine ?: return@Button
                                    if (!hasMaskContent || saving || autoSelectBusy) return@Button
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    saving = true
                                    val snapshot = strokes.toList()
                                    val alphaSnapshot = currentEngine.extractAlphaBytes()
                                    val w = currentEngine.width
                                    val h = currentEngine.height
                                    scope.launch {
                                        try {
                                            val file = withContext(Dispatchers.IO) {
                                                writeMaskPng(context, w, h, alphaSnapshot)
                                            }
                                            onApply(file, snapshot)
                                        } catch (e: CancellationException) {
                                            throw e
                                        } catch (e: Exception) {
                                            saving = false
                                            Toast.makeText(
                                                context,
                                                e.message ?: "Could not render mask",
                                                Toast.LENGTH_LONG,
                                            ).show()
                                        }
                                    }
                                },
                                enabled = !saving && !autoSelectBusy && engine != null && hasMaskContent,
                                shape = UpscalerRadii.Sharp,
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = UpscalerColors.Accent,
                                    contentColor = UpscalerColors.OnAccent,
                                    disabledContainerColor = UpscalerColors.AccentSoft,
                                    disabledContentColor = UpscalerColors.Weak,
                                ),
                                modifier = Modifier
                                    .weight(1.4f)
                                    .height(42.dp),
                            ) {
                                Text(
                                    text = if (saving) "SAVING…" else "APPLY MASK",
                                    fontFamily = FontFamily.Monospace,
                                    fontWeight = FontWeight.Bold,
                                    fontSize = 12.sp,
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}

private fun DrawScope.drawMaskStroke(
    stroke: MaskStroke,
    canvasW: Float = size.width,
    canvasH: Float = size.height,
) {
    if (stroke.points.isEmpty()) return
    val longSide = max(canvasW, canvasH)
    val strokeWidth = (stroke.radius * longSide * 2f).coerceAtLeast(2f)
    val color = if (stroke.erase) Color.Transparent else UpscalerColors.Accent
    val blendMode = if (stroke.erase) BlendMode.Clear else BlendMode.SrcOver

    if (stroke.points.size == 1) {
        val p = stroke.points[0]
        drawCircle(
            color = color,
            radius = strokeWidth / 2f,
            center = Offset(p.x * canvasW, p.y * canvasH),
            blendMode = blendMode,
        )
        return
    }

    val path = Path().apply {
        val first = stroke.points[0]
        moveTo(first.x * canvasW, first.y * canvasH)
        for (i in 1 until stroke.points.size) {
            val prev = stroke.points[i - 1]
            val cur = stroke.points[i]
            val px = prev.x * canvasW
            val py = prev.y * canvasH
            val cx = cur.x * canvasW
            val cy = cur.y * canvasH
            quadraticTo(px, py, (px + cx) / 2f, (py + cy) / 2f)
        }
        val last = stroke.points.last()
        lineTo(last.x * canvasW, last.y * canvasH)
    }

    drawPath(
        path = path,
        color = color,
        style = Stroke(width = strokeWidth, cap = StrokeCap.Round, join = StrokeJoin.Round),
        blendMode = blendMode,
    )
}
