package com.upscaler.companion.ui

import android.annotation.SuppressLint
import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
import android.content.pm.ActivityInfo
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.BitmapRegionDecoder
import android.graphics.Gainmap
import android.graphics.Matrix
import android.graphics.Rect
import android.graphics.drawable.BitmapDrawable
import android.media.ExifInterface
import android.os.Build
import androidx.compose.animation.core.animate
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateCentroid
import androidx.compose.foundation.gestures.calculatePan
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.clipRect
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntRect
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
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
import kotlin.math.abs
import kotlin.math.ceil
import kotlin.math.floor
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/** Strict 48.0 MB combined bitmap + Gainmap heap ceiling for zoomable image inspection. */
internal const val MAX_DISPLAY_BYTES = 48_000_000L
internal const val MIN_TILE_BYTES = 4_000_000L

/**
 * Pure heap-budget calculation for zoomed detail tiles under the strict 48.0 MB ceiling.
 *
 * Accounts for both the resident overview bitmap ([wholeAllocationBytes]) and the per-pixel
 * UltraHDR Gainmap overhead (`gainmapAreaRatio * gainmapBpp`), preventing 106+ MB heap spikes
 * on Android 14+ UltraHDR decodes.
 */
fun computeMaxTilePixels(
    wholeAllocationBytes: Long,
    gainmapAreaRatio: Double,
    gainmapBpp: Double,
): Long {
    val availableTileBytes = (MAX_DISPLAY_BYTES - wholeAllocationBytes.coerceAtLeast(0L)).coerceAtLeast(MIN_TILE_BYTES)
    val effectiveBpp = 4.0 + gainmapAreaRatio.coerceAtLeast(0.0) * gainmapBpp.coerceAtLeast(0.0)
    return (availableTileBytes / effectiveBpp).toLong().coerceAtLeast(1L)
}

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

    /** Every how many pixels to read of [part]: as sharp as the screen shows, within [maxPixels]. */
    fun sample(z: Zoom, part: IntRect, maxPixels: Long = MAX_PIXELS): Int {
        var s = 1
        while (s * 2 * ratio * z.scale <= 1f) s *= 2
        return sampleWithin(part.size, maxPixels, s)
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
    val hasGainmap: Boolean,
    val maxTilePixels: Long,
    private val turned: Int,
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
                    val options = BitmapFactory.Options().apply {
                        inSampleSize = fit.sample(zoom, part, maxTilePixels)
                    }
                    parts.decodeRegion(Rect(part.left, part.top, part.right, part.bottom), options)?.let { it.asImageBitmap() to part }
                }
            } else {
                val s = Fit.sampleWithin(size, maxTilePixels)
                val targetW = (size.width / s).coerceAtLeast(1)
                val targetH = (size.height / s).coerceAtLeast(1)
                loadWithGainmapExif(context, file, targetW, targetH, turned)?.let {
                    it.asImageBitmap() to IntRect(IntOffset.Zero, size)
                }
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

private fun exifMatrix(orientation: Int): Matrix? = when (orientation) {
    ExifInterface.ORIENTATION_FLIP_HORIZONTAL -> Matrix().apply { setScale(-1f, 1f) }
    ExifInterface.ORIENTATION_ROTATE_180 -> Matrix().apply { setRotate(180f) }
    ExifInterface.ORIENTATION_FLIP_VERTICAL -> Matrix().apply { setRotate(180f); postScale(-1f, 1f) }
    ExifInterface.ORIENTATION_TRANSPOSE -> Matrix().apply { setRotate(90f); postScale(-1f, 1f) }
    ExifInterface.ORIENTATION_ROTATE_90 -> Matrix().apply { setRotate(90f) }
    ExifInterface.ORIENTATION_TRANSVERSE -> Matrix().apply { setRotate(-90f); postScale(-1f, 1f) }
    ExifInterface.ORIENTATION_ROTATE_270 -> Matrix().apply { setRotate(270f) }
    else -> null
}

/**
 * Rotates [src] according to EXIF [orientation] while preserving Android 14+ UltraHDR `Gainmap`
 * metadata and transforming `gainmapContents` with the identical matrix.
 */
internal fun rotateBitmapPreservingGainmap(src: Bitmap, orientation: Int): Bitmap {
    val matrix = exifMatrix(orientation) ?: return src
    val rotated = Bitmap.createBitmap(src, 0, 0, src.width, src.height, matrix, true)
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && src.hasGainmap() && !rotated.hasGainmap()) {
        val srcGainmap = src.gainmap
        if (srcGainmap != null) {
            val gmSrc = srcGainmap.gainmapContents
            val gmRotated = Bitmap.createBitmap(gmSrc, 0, 0, gmSrc.width, gmSrc.height, matrix, true)
            rotated.gainmap = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.VANILLA_ICE_CREAM) {
                Gainmap(srcGainmap, gmRotated)
            } else {
                Gainmap(gmRotated).apply {
                    val rMin = srcGainmap.ratioMin
                    val rMax = srcGainmap.ratioMax
                    val gamma = srcGainmap.gamma
                    val epsSdr = srcGainmap.epsilonSdr
                    val epsHdr = srcGainmap.epsilonHdr
                    setRatioMin(rMin[0], rMin[1], rMin[2])
                    setRatioMax(rMax[0], rMax[1], rMax[2])
                    setGamma(gamma[0], gamma[1], gamma[2])
                    setEpsilonSdr(epsSdr[0], epsSdr[1], epsSdr[2])
                    setEpsilonHdr(epsHdr[0], epsHdr[1], epsHdr[2])
                    displayRatioForFullHdr = srcGainmap.displayRatioForFullHdr
                    minDisplayRatioForHdrTransition = srcGainmap.minDisplayRatioForHdrTransition
                }
            }
        }
    }
    return rotated
}

/** Decodes a picture to fit in [width] x [height], preserving EXIF orientation and API 34+ Gainmaps. */
private suspend fun loadWithGainmapExif(
    context: Context,
    file: File,
    width: Int,
    height: Int,
    orientation: Int,
): Bitmap? {
    // On API 34+ with EXIF rotation, decode directly with BitmapFactory and rotate both base + Gainmap
    // so UltraHDR metadata is not stripped by software canvas EXIF transforms.
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && orientation > ExifInterface.ORIENTATION_NORMAL) {
        val direct = runCatching {
            val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            BitmapFactory.decodeFile(file.path, bounds)
            val rawW = bounds.outWidth
            val rawH = bounds.outHeight
            if (rawW > 0 && rawH > 0) {
                val targetLong = max(width, height).coerceAtLeast(1)
                var sample = 1
                while (max(rawW, rawH) / (sample * 2) >= targetLong) sample *= 2
                val opts = BitmapFactory.Options().apply {
                    inSampleSize = sample
                    inPreferredConfig = Bitmap.Config.ARGB_8888
                }
                val raw = BitmapFactory.decodeFile(file.path, opts)
                if (raw != null) {
                    val rotated = rotateBitmapPreservingGainmap(raw, orientation)
                    if (rotated !== raw) raw.recycle()
                    rotated
                } else {
                    null
                }
            } else {
                null
            }
        }.getOrNull()
        if (direct != null) return direct
    }

    val request = ImageRequest.Builder(context)
        .data(file)
        .size(width.coerceAtLeast(1), height.coerceAtLeast(1))
        .precision(Precision.INEXACT)
        .build()
    return (context.imageLoader.execute(request).drawable as? BitmapDrawable)?.bitmap
}

private fun bitmapAllocationAndGainmapMetrics(bitmap: Bitmap): Triple<Boolean, Long, Long> {
    var totalAlloc = bitmap.allocationByteCount.toLong()
    var hasGainmap = false
    var gainmapAreaRatio = 0.0
    var gainmapBpp = 0.0
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && bitmap.hasGainmap()) {
        val gm = bitmap.gainmap?.gainmapContents
        if (gm != null && gm.width > 0 && gm.height > 0) {
            hasGainmap = true
            totalAlloc += gm.allocationByteCount.toLong()
            val basePixels = (bitmap.width.toDouble() * bitmap.height.toDouble()).coerceAtLeast(1.0)
            gainmapAreaRatio = (gm.width.toDouble() * gm.height.toDouble()) / basePixels
            gainmapBpp = when (gm.config) {
                Bitmap.Config.ALPHA_8 -> 1.0
                Bitmap.Config.RGB_565 -> 2.0
                Bitmap.Config.RGBA_F16 -> 8.0
                else -> 4.0
            }
        }
    }
    val maxTile = computeMaxTilePixels(totalAlloc, gainmapAreaRatio, gainmapBpp)
    return Triple(hasGainmap, totalAlloc, maxTile)
}

@SuppressLint("ExifInterface")
private suspend fun openPicture(context: Context, file: File, view: IntSize): Opened? = withContext(Dispatchers.IO) {
    val maxSide = max(view.width, view.height).coerceAtLeast(1080)
    val turned = runCatching { ExifInterface(file.path).getAttributeInt(ExifInterface.TAG_ORIENTATION, 0) }.getOrDefault(0)
    val whole = loadWithGainmapExif(context, file, maxSide, maxSide, turned) ?: return@withContext null
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeFile(file.path, bounds)
    val size = when {
        bounds.outWidth <= 0 || bounds.outHeight <= 0 -> IntSize(whole.width, whole.height)
        turned >= ExifInterface.ORIENTATION_TRANSPOSE -> IntSize(bounds.outHeight, bounds.outWidth)
        else -> IntSize(bounds.outWidth, bounds.outHeight)
    }
    val (hasGainmap, _, maxTilePixels) = bitmapAllocationAndGainmapMetrics(whole)
    // Its parts lie as the file has them, not as it is to be seen.
    val parts = if (turned > ExifInterface.ORIENTATION_NORMAL) null else runCatching {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            BitmapRegionDecoder.newInstance(file.path)
        } else {
            @Suppress("DEPRECATION")
            BitmapRegionDecoder.newInstance(file.path, false)
        }
    }.getOrNull()
    Opened(whole.asImageBitmap(), size, hasGainmap, maxTilePixels, turned, parts, context.applicationContext, file)
}

private tailrec fun Context.findActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext.findActivity()
    else -> null
}

/**
 * Shows a picture that can be pinched, dragged and double tapped. However large it is, no more of
 * it is in memory than the screen shows (within a strict 48.0 MB UltraHDR-aware tile budget).
 *
 * When [compareFile] is provided, enables a synchronized-zoom draggable Signal Red (`#EF4444`)
 * **Before | After** split divider comparing [compareFile] (left) against [file] (right).
 */
@Composable
fun ZoomablePicture(
    file: File,
    name: String,
    onUnreadable: () -> Unit,
    modifier: Modifier = Modifier,
    compareFile: File? = null,
) {
    val context = LocalContext.current
    val activity = remember(context) { context.findActivity() }
    val density = LocalDensity.current
    val haptic = LocalHapticFeedback.current
    val scope = rememberCoroutineScope()

    BoxWithConstraints(modifier) {
        val view = IntSize(constraints.maxWidth, constraints.maxHeight)
        if (view.width <= 0 || view.height <= 0) return@BoxWithConstraints

        var opened by remember(file) { mutableStateOf<Opened?>(null) }
        var compareOpened by remember(compareFile) { mutableStateOf<Opened?>(null) }

        LaunchedEffect(file) {
            val new = openPicture(context, file, view)
            if (new == null) onUnreadable() else opened = new
        }
        LaunchedEffect(compareFile) {
            compareOpened = if (compareFile != null && compareFile.isFile) {
                openPicture(context, compareFile, view)
            } else {
                null
            }
        }
        DisposableEffect(opened) {
            val current = opened
            onDispose {
                if (current != null) {
                    decoderCloseScope.launch { current.close() }
                }
            }
        }
        DisposableEffect(compareOpened) {
            val current = compareOpened
            onDispose {
                if (current != null) {
                    decoderCloseScope.launch { current.close() }
                }
            }
        }

        val picture = opened ?: return@BoxWithConstraints
        val beforePicture = compareOpened
        val hasGainmap = picture.hasGainmap || (beforePicture?.hasGainmap == true)

        DisposableEffect(activity, hasGainmap) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && activity != null && hasGainmap) {
                val window = activity.window
                val previousMode = window.colorMode
                window.colorMode = ActivityInfo.COLOR_MODE_HDR
                onDispose {
                    window.colorMode = previousMode
                }
            } else {
                onDispose {}
            }
        }

        val fit = remember(picture, view) { Fit(view, picture.size) }
        val beforeFit = remember(beforePicture, view) { beforePicture?.let { Fit(view, it.size) } }
        var zoom by remember(picture) { mutableStateOf(Zoom()) }
        var detail by remember(picture) { mutableStateOf<Pair<ImageBitmap, IntRect>?>(null) }
        var beforeDetail by remember(beforePicture) { mutableStateOf<Pair<ImageBitmap, IntRect>?>(null) }
        var moving by remember(picture) { mutableStateOf<Job?>(null) }
        var splitFraction by remember(file, compareFile) { mutableFloatStateOf(0.5f) }

        LaunchedEffect(picture, fit, zoom, beforePicture) {
            // The whole one is as sharp as the screen until it is zoomed.
            val needAfterDetail = picture.whole.width < picture.size.width * min(1f, fit.ratio * zoom.scale) * 0.95f
            if (!needAfterDetail) {
                detail = null
                beforeDetail = null
                return@LaunchedEffect
            }
            // While the fingers still move, what is there has to do.
            delay(120)
            val part = fit.visible(zoom)
            if (detail == null || picture.inParts) {
                picture.detail(fit, zoom, part)?.let { detail = it }
            }
            if (beforePicture != null && beforeFit != null) {
                val mappedPart = mapRectProportionally(part, picture.size, beforePicture.size)
                if (beforeDetail == null || beforePicture.inParts) {
                    beforePicture.detail(beforeFit, zoom, mappedPart)?.let { (bmp, _) ->
                        beforeDetail = bmp to part
                    }
                }
            }
        }

        val middle = Offset(view.width / 2f, view.height / 2f)
        val hitSlopPx = with(density) { 28.dp.toPx() }
        val lineWidthPx = with(density) { 2.dp.toPx() }
        val handleW = with(density) { 18.dp.toPx() }
        val handleH = with(density) { 44.dp.toPx() }

        val latestZoom by rememberUpdatedState(zoom)
        val latestFit by rememberUpdatedState(fit)
        val latestBefore by rememberUpdatedState(beforePicture)
        val latestSplit by rememberUpdatedState(splitFraction)

        Box(Modifier.fillMaxSize()) {
            Canvas(
                Modifier
                    .fillMaxSize()
                    .semantics { contentDescription = name }
                    .pointerInput(picture, view.width) {
                        awaitEachGesture {
                            val firstDown = awaitFirstDown(requireUnconsumed = false)
                            val splitX = view.width * latestSplit
                            var draggingSplit = latestBefore != null && abs(firstDown.position.x - splitX) <= hitSlopPx
                            var lockedToTransform = false
                            var inCenterZone = latestSplit in 0.48f..0.52f

                            while (true) {
                                val event = awaitPointerEvent()
                                val pressedCount = event.changes.count { it.pressed }
                                if (pressedCount == 0) break

                                if (pressedCount >= 2) {
                                    // Immediately abort split drag when a 2nd finger touches down so pinch/pan zoom is never hijacked.
                                    draggingSplit = false
                                    lockedToTransform = true
                                    val zoomChange = event.calculateZoom()
                                    val panChange = event.calculatePan()
                                    val centroid = event.calculateCentroid(useCurrent = true)
                                    if (zoomChange != 1f || panChange != Offset.Zero) {
                                        moving?.cancel()
                                        zoom = latestFit.change(latestZoom, zoomChange, centroid - middle, panChange)
                                    }
                                    event.changes.forEach { it.consume() }
                                } else if (draggingSplit && !lockedToTransform) {
                                    val active = event.changes.firstOrNull { it.pressed } ?: break
                                    if (active.positionChanged()) {
                                        val raw = (active.position.x / view.width.toFloat()).coerceIn(0.05f, 0.95f)
                                        val (snapped, nowCenter, shouldTick) = computeSplitCenterSnap(raw, inCenterZone)
                                        if (shouldTick) {
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        }
                                        inCenterZone = nowCenter
                                        splitFraction = snapped
                                        active.consume()
                                    }
                                } else {
                                    val panChange = event.calculatePan()
                                    if (latestZoom.scale > 1.01f && panChange != Offset.Zero) {
                                        moving?.cancel()
                                        zoom = latestFit.change(latestZoom, 1f, Offset.Zero, panChange)
                                        event.changes.forEach { if (it.positionChanged()) it.consume() }
                                    }
                                }
                            }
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
                val wholeRect = IntRect(IntOffset.Zero, picture.size)
                if (beforePicture == null) {
                    draw(picture.whole, fit, zoom, wholeRect)
                    detail?.let { (image, part) -> draw(image, fit, zoom, part) }
                } else {
                    val splitX = (size.width * splitFraction).coerceIn(0f, size.width)
                    // Left side: BEFORE (pre-upscale source aligned into the same destination frame)
                    clipRect(left = 0f, top = 0f, right = splitX, bottom = size.height) {
                        draw(beforePicture.whole, fit, zoom, wholeRect)
                        beforeDetail?.let { (image, part) -> draw(image, fit, zoom, part) }
                    }
                    // Right side: AFTER (upscaled result)
                    clipRect(left = splitX, top = 0f, right = size.width, bottom = size.height) {
                        draw(picture.whole, fit, zoom, wholeRect)
                        detail?.let { (image, part) -> draw(image, fit, zoom, part) }
                    }
                    // Signal Red vertical divider + tactile grab pill
                    drawLine(
                        color = UpscalerColors.Accent,
                        start = Offset(splitX, 0f),
                        end = Offset(splitX, size.height),
                        strokeWidth = lineWidthPx,
                    )
                    val pillTop = (size.height - handleH) / 2f
                    drawRoundRect(
                        color = UpscalerColors.Accent,
                        topLeft = Offset(splitX - handleW / 2f, pillTop),
                        size = Size(handleW, handleH),
                        cornerRadius = CornerRadius(4.dp.toPx(), 4.dp.toPx()),
                    )
                    // Crisp white center grip ticks
                    val gripHalf = 6.dp.toPx()
                    val gripOffset = 2.5.dp.toPx()
                    drawLine(
                        color = UpscalerColors.OnAccent,
                        start = Offset(splitX - gripOffset, size.height / 2f - gripHalf),
                        end = Offset(splitX - gripOffset, size.height / 2f + gripHalf),
                        strokeWidth = 1.5.dp.toPx(),
                    )
                    drawLine(
                        color = UpscalerColors.OnAccent,
                        start = Offset(splitX + gripOffset, size.height / 2f - gripHalf),
                        end = Offset(splitX + gripOffset, size.height / 2f + gripHalf),
                        strokeWidth = 1.5.dp.toPx(),
                    )
                }
            }

            if (beforePicture != null) {
                CompareBadge(
                    text = "BEFORE",
                    modifier = Modifier
                        .align(Alignment.TopStart)
                        .statusBarsPadding()
                        .padding(start = 12.dp, top = 52.dp),
                )
                CompareBadge(
                    text = "AFTER",
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .statusBarsPadding()
                        .padding(end = 12.dp, top = 52.dp),
                )
            }
        }
    }
}

@Composable
private fun CompareBadge(text: String, modifier: Modifier = Modifier) {
    Box(
        modifier = modifier
            .clip(UpscalerRadii.Sharp)
            .background(UpscalerColors.Bg.copy(alpha = 0.82f))
            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
            .padding(horizontal = 8.dp, vertical = 3.dp),
    ) {
        Text(
            text = text,
            color = UpscalerColors.Text,
            fontFamily = FontFamily.Monospace,
            fontWeight = FontWeight.Bold,
            fontSize = 10.sp,
            letterSpacing = 0.6.sp,
        )
    }
}

private fun mapRectProportionally(part: IntRect, fromSize: IntSize, toSize: IntSize): IntRect {
    val sx = toSize.width.toFloat() / fromSize.width.coerceAtLeast(1)
    val sy = toSize.height.toFloat() / fromSize.height.coerceAtLeast(1)
    val left = floor(part.left * sx).toInt().coerceIn(0, (toSize.width - 1).coerceAtLeast(0))
    val top = floor(part.top * sy).toInt().coerceIn(0, (toSize.height - 1).coerceAtLeast(0))
    val right = ceil(part.right * sx).toInt().coerceIn(left + 1, toSize.width.coerceAtLeast(1))
    val bottom = ceil(part.bottom * sy).toInt().coerceIn(top + 1, toSize.height.coerceAtLeast(1))
    return IntRect(left, top, right, bottom)
}

/**
 * Computes Before|After divider position with subtle 50% center-zone snap (`0.48..0.52`) and
 * one-shot haptic tick hysteresis when entering the center band.
 */
internal fun computeSplitCenterSnap(
    rawFraction: Float,
    wasInCenter: Boolean,
): Triple<Float, Boolean, Boolean> {
    val clamped = rawFraction.coerceIn(0.05f, 0.95f)
    val nowInCenter = clamped in 0.48f..0.52f
    val applied = if (nowInCenter) 0.5f else clamped
    val tick = nowInCenter && !wasInCenter
    return Triple(applied, nowInCenter, tick)
}

private fun DrawScope.draw(image: ImageBitmap, fit: Fit, zoom: Zoom, part: IntRect) {
    val (corner, size) = fit.onScreen(zoom, part)
    drawImage(
        image,
        dstOffset = IntOffset(corner.x.roundToInt(), corner.y.roundToInt()),
        dstSize = IntSize(size.x.roundToInt().coerceAtLeast(1), size.y.roundToInt().coerceAtLeast(1)),
    )
}
