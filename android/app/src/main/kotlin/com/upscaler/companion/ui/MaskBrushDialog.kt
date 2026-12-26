package com.upscaler.companion.ui

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas as AndroidCanvas
import android.graphics.Color as AndroidColor
import android.graphics.Paint as AndroidPaint
import android.graphics.Path as AndroidPath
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
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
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
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.CompositingStrategy
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil.compose.AsyncImage
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File
import java.io.FileOutputStream
import java.util.UUID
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
 * Rasterizes [strokes] onto a black-and-white `ARGB_8888` PNG (white = edit/inpaint,
 * black = preserve) preserving the photo's aspect ratio up to 1024px on the long side,
 * and stages it in `filesDir/staged/mask-<uuid>.png`.
 */
fun renderMaskPng(context: Context, width: Int, height: Int, strokes: List<MaskStroke>): File {
    val safeW = width.coerceAtLeast(1)
    val safeH = height.coerceAtLeast(1)
    val maxSide = 1024
    val (outW, outH) = when {
        max(safeW, safeH) <= maxSide -> safeW to safeH
        safeW >= safeH -> maxSide to (safeH.toFloat() * maxSide / safeW).roundToInt().coerceAtLeast(1)
        else -> (safeW.toFloat() * maxSide / safeH).roundToInt().coerceAtLeast(1) to maxSide
    }

    val bitmap = Bitmap.createBitmap(outW, outH, Bitmap.Config.ARGB_8888)
    try {
        val canvas = AndroidCanvas(bitmap)
        canvas.drawColor(AndroidColor.BLACK)
        val longSide = max(outW, outH).toFloat()
        val paint = AndroidPaint(AndroidPaint.ANTI_ALIAS_FLAG).apply {
            strokeCap = AndroidPaint.Cap.ROUND
            strokeJoin = AndroidPaint.Join.ROUND
        }

        for (stroke in strokes) {
            if (stroke.points.isEmpty()) continue
            paint.color = if (stroke.erase) AndroidColor.BLACK else AndroidColor.WHITE
            val strokePx = (stroke.radius * longSide * 2f).coerceAtLeast(2f)
            if (stroke.points.size == 1) {
                val p = stroke.points[0]
                paint.style = AndroidPaint.Style.FILL
                canvas.drawCircle(p.x * outW, p.y * outH, strokePx / 2f, paint)
            } else {
                paint.style = AndroidPaint.Style.STROKE
                paint.strokeWidth = strokePx
                val path = AndroidPath()
                val first = stroke.points[0]
                path.moveTo(first.x * outW, first.y * outH)
                for (i in 1 until stroke.points.size) {
                    val prev = stroke.points[i - 1]
                    val cur = stroke.points[i]
                    val px = prev.x * outW
                    val py = prev.y * outH
                    val cx = cur.x * outW
                    val cy = cur.y * outH
                    path.quadTo(px, py, (px + cx) / 2f, (py + cy) / 2f)
                }
                val last = stroke.points.last()
                path.lineTo(last.x * outW, last.y * outH)
                canvas.drawPath(path, paint)
            }
        }

        val stagedDir = File(context.filesDir, "staged").apply { mkdirs() }
        val outFile = File(stagedDir, "mask-${UUID.randomUUID()}.png")
        FileOutputStream(outFile).use { stream ->
            check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, stream)) { "Could not save mask PNG" }
            stream.flush()
        }
        return outFile
    } finally {
        bitmap.recycle()
    }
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

/**
 * Paints the part of a photo to change. A whole screen, shown in place of the one that asks for it:
 * a dialog this tall loses its lower buttons under the edge of newer phones.
 * 1-finger drag paints/erases connected strokes; 2-finger pinch/drag zooms and pans.
 */
@Composable
fun MaskBrushScreen(
    photoUri: Uri,
    initialStrokes: List<MaskStroke> = emptyList(),
    onDismiss: () -> Unit,
    onApply: (File, List<MaskStroke>) -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val density = LocalDensity.current

    var photoSize by remember(photoUri) { mutableStateOf<IntSize?>(null) }
    var strokes by remember(photoUri) { mutableStateOf(initialStrokes) }
    var activeStroke by remember(photoUri) { mutableStateOf<MaskStroke?>(null) }
    var eraseMode by remember { mutableStateOf(false) }
    var brushRadius by remember { mutableFloatStateOf(0.045f) }
    var zoom by remember(photoUri) { mutableFloatStateOf(1f) }
    var pan by remember(photoUri) { mutableStateOf(Offset.Zero) }
    var saving by remember { mutableStateOf(false) }

    val latestErase by rememberUpdatedState(eraseMode)
    val latestBrushRadius by rememberUpdatedState(brushRadius)
    val latestZoom by rememberUpdatedState(zoom)
    val latestPan by rememberUpdatedState(pan)

    LaunchedEffect(photoUri) {
        photoSize = decodePhotoBounds(context, photoUri)
    }

    BackHandler { if (!saving) onDismiss() }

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
                                text = "1 FINGER PAINT · 2 FINGERS ZOOM/PAN",
                                color = UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 9.sp,
                                letterSpacing = 0.4.sp,
                            )
                        }
                        if (zoom > 1.05f) {
                            CompactActionButton(
                                label = "1×",
                                accent = false,
                                enabled = !saving,
                                onClick = {
                                    zoom = 1f
                                    pan = Offset.Zero
                                },
                            )
                        }
                        CompactActionButton(
                            label = "UNDO",
                            accent = false,
                            enabled = !saving && strokes.isNotEmpty(),
                            onClick = { strokes = strokes.dropLast(1) },
                        )
                        CompactActionButton(
                            label = "CLEAR",
                            accent = false,
                            enabled = !saving && strokes.isNotEmpty(),
                            onClick = { strokes = emptyList() },
                        )
                    }
                    HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
                }
            }

            // Centered interactive photo + translucent Signal Red mask canvas
            BoxWithConstraints(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f)
                    .background(UpscalerColors.Bg)
                    .clipToBounds(),
                contentAlignment = Alignment.Center,
            ) {
                val resolvedSize = photoSize
                if (resolvedSize == null) {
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
                            .pointerInput(resolvedSize, boxW, boxH) {
                            awaitEachGesture {
                                val firstDown = awaitFirstDown(requireUnconsumed = false)
                                val startScreen = firstDown.position
                                val startNorm = toNormalizedPhoto(startScreen)
                                var isTransforming = false
                                var points: MutableList<Offset>? = null

                                while (true) {
                                    val event = awaitPointerEvent()
                                    val pressed = event.changes.filter { it.pressed }

                                    if (pressed.size >= 2) {
                                        val currentPoints = points
                                        if (currentPoints != null && currentPoints.size >= 6) {
                                            strokes = strokes + MaskStroke(
                                                points = currentPoints.toList(),
                                                radius = latestBrushRadius,
                                                erase = latestErase,
                                            )
                                        }
                                        points = null
                                        activeStroke = null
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
                                        val curNorm = toNormalizedPhoto(change.position)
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
                                    } else if (pressed.isEmpty()) {
                                        if (!isTransforming) {
                                            val finished = points
                                            if (finished != null && finished.isNotEmpty()) {
                                                strokes = strokes + MaskStroke(
                                                    points = finished.toList(),
                                                    radius = latestBrushRadius,
                                                    erase = latestErase,
                                                )
                                            } else if (startNorm.x in 0f..1f && startNorm.y in 0f..1f) {
                                                strokes = strokes + MaskStroke(
                                                    points = listOf(startNorm),
                                                    radius = latestBrushRadius,
                                                    erase = latestErase,
                                                )
                                            }
                                        }
                                        activeStroke = null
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
                        // Offscreen layer with 0x88 alpha (~0.533f) renders translucent Signal Red
                        // without double-blending overlaps, while ERASE cleanly cuts with BlendMode.Clear.
                        Canvas(
                            modifier = Modifier
                                .fillMaxSize()
                                .graphicsLayer(
                                    alpha = 0x88 / 255f,
                                    compositingStrategy = CompositingStrategy.Offscreen,
                                ),
                        ) {
                            for (stroke in strokes) {
                                drawMaskStroke(stroke)
                            }
                            activeStroke?.let { drawMaskStroke(it) }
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
                        // Mode toggle + brush size slider
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Segments(
                                all = listOf(false to "PAINT", true to "ERASE"),
                                selected = eraseMode,
                                modifier = Modifier.width(148.dp),
                                onSelect = { eraseMode = it },
                            )
                            Box(
                                modifier = Modifier
                                    .size(28.dp)
                                    .clip(UpscalerRadii.Sharp)
                                    .background(UpscalerColors.Bg)
                                    .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp),
                                contentAlignment = Alignment.Center,
                            ) {
                                val dotDp = (6f + ((brushRadius - 0.01f) / 0.11f) * 14f).dp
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
                                enabled = !saving,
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
                                enabled = !saving,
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
                                    val dims = photoSize ?: return@Button
                                    if (strokes.isEmpty() || saving) return@Button
                                    saving = true
                                    val snapshot = strokes.toList()
                                    scope.launch {
                                        try {
                                            val file = withContext(Dispatchers.IO) {
                                                renderMaskPng(context, dims.width, dims.height, snapshot)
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
                                enabled = !saving && photoSize != null && strokes.isNotEmpty(),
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

private fun DrawScope.drawMaskStroke(stroke: MaskStroke) {
    if (stroke.points.isEmpty()) return
    val longSide = max(size.width, size.height)
    val strokeWidth = (stroke.radius * longSide * 2f).coerceAtLeast(2f)
    val color = if (stroke.erase) Color.Transparent else UpscalerColors.Accent
    val blendMode = if (stroke.erase) BlendMode.Clear else BlendMode.SrcOver

    if (stroke.points.size == 1) {
        val p = stroke.points[0]
        drawCircle(
            color = color,
            radius = strokeWidth / 2f,
            center = Offset(p.x * size.width, p.y * size.height),
            blendMode = blendMode,
        )
        return
    }

    val path = Path().apply {
        val first = stroke.points[0]
        moveTo(first.x * size.width, first.y * size.height)
        for (i in 1 until stroke.points.size) {
            val prev = stroke.points[i - 1]
            val cur = stroke.points[i]
            val px = prev.x * size.width
            val py = prev.y * size.height
            val cx = cur.x * size.width
            val cy = cur.y * size.height
            quadraticTo(px, py, (px + cx) / 2f, (py + cy) / 2f)
        }
        val last = stroke.points.last()
        lineTo(last.x * size.width, last.y * size.height)
    }

    drawPath(
        path = path,
        color = color,
        style = Stroke(width = strokeWidth, cap = StrokeCap.Round, join = StrokeJoin.Round),
        blendMode = blendMode,
    )
}
