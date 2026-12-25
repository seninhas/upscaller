package com.upscaler.companion.ui

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.BitmapRegionDecoder
import android.graphics.Rect
import android.graphics.drawable.BitmapDrawable
import android.media.ExifInterface
import android.os.Build
import androidx.compose.animation.core.animate
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntRect
import androidx.compose.ui.unit.IntSize
import coil.imageLoader
import coil.request.ImageRequest
import coil.size.Precision
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import java.io.File
import kotlin.math.ceil
import kotlin.math.floor
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/** Where a picture is: [scale] 1 fits it in the view, [offset] is from the view's middle to its own. */
data class Zoom(val scale: Float = 1f, val offset: Offset = Offset.Zero)

/** The sums of a picture of [picture] pixels in a view of [view] pixels. */
class Fit(private val view: IntSize, private val picture: IntSize) {
    /** Screen pixels for each of the picture's own when it fits. */
    val ratio = min(view.width.toFloat() / picture.width, view.height.toFloat() / picture.height)

    /** Close enough to see single pixels, also of a very large picture. */
    val maxScale = max(4f, 3f / ratio)

    /** What a double tap goes to: every pixel of the picture on one of the screen, if that is about a zoom at all. */
    val tapScale = (1f / ratio).coerceIn(2.5f, 6f).coerceAtMost(maxScale)

    /** Zooms by [factor] around [at] and moves by [pan], both seen from the view's middle. */
    fun change(z: Zoom, factor: Float, at: Offset = Offset.Zero, pan: Offset = Offset.Zero): Zoom {
        val scale = (z.scale * factor).coerceIn(1f, maxScale)
        val offset = at - (at - z.offset) * (scale / z.scale) + pan
        // No further than the edges; along a side that fits, it stays in the middle.
        val x = max(0f, (picture.width * ratio * scale - view.width) / 2)
        val y = max(0f, (picture.height * ratio * scale - view.height) / 2)
        return Zoom(scale, Offset(offset.x.coerceIn(-x, x), offset.y.coerceIn(-y, y)))
    }

    /** The part of the picture on screen, in its own pixels. */
    fun visible(z: Zoom): IntRect {
        val each = ratio * z.scale
        fun low(view: Int, picture: Int, offset: Float) = floor(picture / 2f - (view / 2f + offset) / each).toInt().coerceIn(0, picture - 1)
        fun high(view: Int, picture: Int, offset: Float) = ceil(picture / 2f + (view / 2f - offset) / each).toInt().coerceIn(1, picture)
        return IntRect(
            low(view.width, picture.width, z.offset.x), low(view.height, picture.height, z.offset.y),
            high(view.width, picture.width, z.offset.x), high(view.height, picture.height, z.offset.y),
        )
    }

    /** Where [part] of the picture comes in the view: its top left corner and its size. */
    fun onScreen(z: Zoom, part: IntRect): Pair<Offset, Offset> {
        val each = ratio * z.scale
        val corner = Offset(
            view.width / 2f + z.offset.x + (part.left - picture.width / 2f) * each,
            view.height / 2f + z.offset.y + (part.top - picture.height / 2f) * each,
        )
        return corner to Offset(part.width * each, part.height * each)
    }

    /** Every how many pixels to read of [part]: as sharp as the screen shows, within [MAX_PIXELS]. */
    fun sample(z: Zoom, part: IntRect): Int {
        var s = 1
        while (s * 2 * ratio * z.scale <= 1f) s *= 2
        return sampleWithin(part.size, MAX_PIXELS, s)
    }

    companion object {
        /** 48 MB as a bitmap, more than the screen of any phone has. */
        const val MAX_PIXELS = 12_000_000L

        /** What every phone's graphics can draw in one go. */
        private const val MAX_SIDE = 4096

        /** The first power of two from [from] that brings [size] within the limits. */
        fun sampleWithin(size: IntSize, pixels: Long, from: Int = 1): Int {
            var s = from
            while (size.width.toLong() * size.height / s / s > pixels || max(size.width, size.height) / s > MAX_SIDE) s *= 2
            return s
        }
    }
}

private val decoderCloseScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

/** A picture on this phone: small as a whole, and in parts at full size. */
private class Opened(
    val whole: ImageBitmap,
    val size: IntSize,
    private val parts: BitmapRegionDecoder?,
    private val context: Context,
    private val file: File,
) {
    private val decoderLock = Mutex()
    private var closed = false

    /** [part], as sharp as [zoom] needs it; with a format that has no parts, all of it, as large as is safe. */
    suspend fun detail(fit: Fit, zoom: Zoom, part: IntRect): Pair<ImageBitmap, IntRect>? = withContext(Dispatchers.IO) {
        try {
            if (parts != null) {
                decoderLock.withLock {
                    if (closed) return@withLock null
                    val options = BitmapFactory.Options().apply { inSampleSize = fit.sample(zoom, part) }
                    parts.decodeRegion(Rect(part.left, part.top, part.right, part.bottom), options)?.let { it.asImageBitmap() to part }
                }
            } else {
                val s = Fit.sampleWithin(size, Fit.MAX_PIXELS)
                load(context, file, size.width / s, size.height / s)?.let { it.asImageBitmap() to IntRect(IntOffset.Zero, size) }
            }
        } catch (_: OutOfMemoryError) {
            null
        } catch (_: IllegalArgumentException) {
            null
        } catch (_: IllegalStateException) {
            // Closed meanwhile.
            null
        }
    }

    /** False for formats that only come as a whole: getting that once is enough. */
    val inParts: Boolean get() = parts != null

    suspend fun close() {
        decoderLock.withLock {
            if (!closed) {
                closed = true
                parts?.recycle()
            }
        }
    }
}

/** Decodes a picture to fit in [width] x [height], upright. */
private suspend fun load(context: Context, file: File, width: Int, height: Int): Bitmap? {
    val request = ImageRequest.Builder(context).data(file).size(width.coerceAtLeast(1), height.coerceAtLeast(1))
        .precision(Precision.INEXACT).build()
    return (context.imageLoader.execute(request).drawable as? BitmapDrawable)?.bitmap
}

@SuppressLint("ExifInterface")
private suspend fun openPicture(context: Context, file: File, view: IntSize): Opened? = withContext(Dispatchers.IO) {
    val maxSide = max(view.width, view.height).coerceAtLeast(1080)
    val whole = load(context, file, maxSide, maxSide) ?: return@withContext null
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeFile(file.path, bounds)
    val turned = runCatching { ExifInterface(file.path).getAttributeInt(ExifInterface.TAG_ORIENTATION, 0) }.getOrDefault(0)
    val size = when {
        bounds.outWidth <= 0 || bounds.outHeight <= 0 -> IntSize(whole.width, whole.height)
        turned >= ExifInterface.ORIENTATION_TRANSPOSE -> IntSize(bounds.outHeight, bounds.outWidth)
        else -> IntSize(bounds.outWidth, bounds.outHeight)
    }
    // Its parts lie as the file has them, not as it is to be seen.
    val parts = if (turned > ExifInterface.ORIENTATION_NORMAL) null else runCatching {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            BitmapRegionDecoder.newInstance(file.path)
        } else {
            @Suppress("DEPRECATION")
            BitmapRegionDecoder.newInstance(file.path, false)
        }
    }.getOrNull()
    Opened(whole.asImageBitmap(), size, parts, context.applicationContext, file)
}

/**
 * Shows a picture that can be pinched, dragged and double tapped. However large it is, no more of
 * it is in memory than the screen shows.
 */
@Composable
fun ZoomablePicture(file: File, name: String, onUnreadable: () -> Unit, modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    BoxWithConstraints(modifier) {
        val view = IntSize(constraints.maxWidth, constraints.maxHeight)
        if (view.width <= 0 || view.height <= 0) return@BoxWithConstraints

        var opened by remember(file) { mutableStateOf<Opened?>(null) }
        LaunchedEffect(file) {
            val new = openPicture(context, file, view)
            if (new == null) onUnreadable() else opened = new
        }
        DisposableEffect(opened) {
            val current = opened
            onDispose {
                if (current != null) {
                    decoderCloseScope.launch { current.close() }
                }
            }
        }
        val picture = opened ?: return@BoxWithConstraints
        val fit = remember(picture, view) { Fit(view, picture.size) }
        var zoom by remember(picture) { mutableStateOf(Zoom()) }
        var detail by remember(picture) { mutableStateOf<Pair<ImageBitmap, IntRect>?>(null) }
        var moving by remember(picture) { mutableStateOf<Job?>(null) }

        LaunchedEffect(picture, fit, zoom) {
            // The whole one is as sharp as the screen until it is zoomed.
            if (picture.whole.width >= picture.size.width * min(1f, fit.ratio * zoom.scale) * 0.95f) {
                detail = null
                return@LaunchedEffect
            }
            // While the fingers still move, what is there has to do.
            delay(120)
            val part = fit.visible(zoom)
            if (detail == null || picture.inParts) {
                picture.detail(fit, zoom, part)?.let { detail = it }
            }
        }

        val middle = Offset(view.width / 2f, view.height / 2f)
        Canvas(
            Modifier
                .fillMaxSize()
                .semantics { contentDescription = name }
                .pointerInput(picture, fit) {
                    detectTransformGestures { at, pan, factor, _ ->
                        moving?.cancel()
                        zoom = fit.change(zoom, factor, at - middle, pan)
                    }
                }
                .pointerInput(picture, fit) {
                    detectTapGestures(onDoubleTap = { at ->
                        moving?.cancel()
                        val start = zoom.scale
                        val end = if (start > 1.05f) 1f else fit.tapScale
                        moving = scope.launch {
                            animate(start, end) { scale, _ -> zoom = fit.change(zoom, scale / zoom.scale, at - middle) }
                        }
                    })
                },
        ) {
            draw(picture.whole, fit, zoom, IntRect(IntOffset.Zero, picture.size))
            detail?.let { (image, part) -> draw(image, fit, zoom, part) }
        }
    }
}

private fun DrawScope.draw(image: ImageBitmap, fit: Fit, zoom: Zoom, part: IntRect) {
    val (corner, size) = fit.onScreen(zoom, part)
    drawImage(
        image,
        dstOffset = IntOffset(corner.x.roundToInt(), corner.y.roundToInt()),
        dstSize = IntSize(size.x.roundToInt().coerceAtLeast(1), size.y.roundToInt().coerceAtLeast(1)),
    )
}
