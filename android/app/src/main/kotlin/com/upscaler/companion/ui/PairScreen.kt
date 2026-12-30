package com.upscaler.companion.ui

import android.Manifest
import android.content.pm.PackageManager
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.Camera
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import com.upscaler.companion.data.PairingUri
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.min

/**
 * Pure-ZXing + CameraX QR scanner (no Google Play Services dependency) for scanning the
 * pairing QR shown by Officina (`upscaler-gui` or `upscaler serve`).
 */
@Composable
fun PairScreen(
    onResult: (String) -> Unit,
    onCancel: () -> Unit,
) {
    val context = LocalContext.current
    val haptic = LocalHapticFeedback.current
    var hasPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
        )
    }
    var statusText by remember { mutableStateOf("ALIGN WITH PC PAIRING QR CODE") }
    var boundCamera by remember { mutableStateOf<Camera?>(null) }
    var torchOn by remember { mutableStateOf(false) }
    val scanned = remember { AtomicBoolean(false) }
    val lastInvalidToastMs = remember { AtomicLong(0L) }

    val askCamera = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        hasPermission = granted
        if (!granted) statusText = "CAMERA PERMISSION REQUIRED"
    }

    LaunchedEffect(Unit) {
        if (!hasPermission) askCamera.launch(Manifest.permission.CAMERA)
    }

    LaunchedEffect(boundCamera, torchOn) {
        val cam = boundCamera ?: return@LaunchedEffect
        if (cam.cameraInfo.hasFlashUnit()) {
            runCatching { cam.cameraControl.enableTorch(torchOn) }
        }
    }

    Box(modifier = Modifier.fillMaxSize().background(UpscalerColors.Bg)) {
        if (hasPermission) {
            QrCameraPreview(
                onCameraBound = { boundCamera = it },
                onQr = { raw ->
                    val parsed = PairingUri.parse(raw)
                    if (parsed != null && scanned.compareAndSet(false, true)) {
                        ContextCompat.getMainExecutor(context).execute {
                            onResult(raw)
                        }
                    } else if (parsed == null) {
                        val now = System.currentTimeMillis()
                        val prev = lastInvalidToastMs.get()
                        if (now - prev >= 2_500L && lastInvalidToastMs.compareAndSet(prev, now)) {
                            ContextCompat.getMainExecutor(context).execute {
                                statusText = "NOT AN OFFICINA / NUNTIUS PAIRING QR"
                                Toast.makeText(
                                    context,
                                    "Not an Officina/Nuntius pairing QR",
                                    Toast.LENGTH_SHORT,
                                ).show()
                            }
                        }
                    }
                },
            )
            // Industrial Signal Red corner-bracket QR framing reticle
            QrFramingReticle(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(bottom = 148.dp),
            )
        }

        // Top overlay bar with statusBarsPadding + contextual TORCH toggle
        Column(
            modifier = Modifier
                .align(Alignment.TopCenter)
                .fillMaxWidth()
                .background(UpscalerColors.Bg.copy(alpha = 0.78f))
                .statusBarsPadding(),
        ) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(52.dp)
                    .padding(horizontal = 12.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = "QR PAIRING SCANNER",
                    color = UpscalerColors.Text,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    fontSize = 12.sp,
                    letterSpacing = 0.8.sp,
                )
                if (hasPermission && boundCamera?.cameraInfo?.hasFlashUnit() == true) {
                    CompactActionButton(
                        label = if (torchOn) "TORCH · ON" else "TORCH",
                        accent = torchOn,
                        onClick = {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            torchOn = !torchOn
                        },
                    )
                }
            }
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
        }

        Column(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth()
                .background(UpscalerColors.Panel),
        ) {
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .navigationBarsPadding()
                    .padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Text(
                    text = "PAIR WITH PC",
                    color = UpscalerColors.Text,
                    fontWeight = FontWeight.Bold,
                    fontSize = 15.sp,
                    letterSpacing = 0.8.sp,
                )
                Text(
                    text = statusText,
                    color = if (statusText.startsWith("NOT AN")) UpscalerColors.Warn else UpscalerColors.Weak,
                    fontFamily = FontFamily.Monospace,
                    fontSize = 11.sp,
                )
                if (!hasPermission) {
                    Button(
                        modifier = Modifier.fillMaxWidth().height(42.dp),
                        shape = UpscalerRadii.Sharp,
                        colors = ButtonDefaults.buttonColors(
                            containerColor = UpscalerColors.Accent,
                            contentColor = UpscalerColors.OnAccent,
                        ),
                        onClick = { askCamera.launch(Manifest.permission.CAMERA) },
                    ) {
                        Text(
                            text = "GRANT CAMERA",
                            fontFamily = FontFamily.Monospace,
                            fontSize = 12.sp,
                            fontWeight = FontWeight.Bold,
                        )
                    }
                }
                OutlinedButton(
                    modifier = Modifier.fillMaxWidth().height(42.dp),
                    shape = UpscalerRadii.Sharp,
                    border = BorderStroke(1.dp, UpscalerColors.Border),
                    colors = ButtonDefaults.outlinedButtonColors(
                        containerColor = UpscalerColors.SurfaceAlt,
                        contentColor = UpscalerColors.Text,
                    ),
                    onClick = onCancel,
                ) {
                    Text(
                        text = "CANCEL",
                        fontFamily = FontFamily.Monospace,
                        fontSize = 12.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                }
            }
        }
    }
}

@Composable
private fun QrFramingReticle(modifier: Modifier = Modifier) {
    Canvas(modifier = modifier) {
        val side = min(size.width, size.height) * 0.62f
        val left = (size.width - side) / 2f
        val top = (size.height - side) / 2f
        val right = left + side
        val bottom = top + side

        // Subtle industrial vignette around the QR target window
        val scrim = Color(0x660F1012)
        drawRect(color = scrim, topLeft = Offset.Zero, size = Size(size.width, top))
        drawRect(color = scrim, topLeft = Offset(0f, bottom), size = Size(size.width, size.height - bottom))
        drawRect(color = scrim, topLeft = Offset(0f, top), size = Size(left, side))
        drawRect(color = scrim, topLeft = Offset(right, top), size = Size(size.width - right, side))

        // Crisp Signal Red L-shaped corner brackets
        val bracket = side * 0.16f
        val stroke = 3.dp.toPx()
        val color = UpscalerColors.Accent

        // Top-left
        drawLine(color, Offset(left, top), Offset(left + bracket, top), strokeWidth = stroke, cap = StrokeCap.Square)
        drawLine(color, Offset(left, top), Offset(left, top + bracket), strokeWidth = stroke, cap = StrokeCap.Square)
        // Top-right
        drawLine(color, Offset(right, top), Offset(right - bracket, top), strokeWidth = stroke, cap = StrokeCap.Square)
        drawLine(color, Offset(right, top), Offset(right, top + bracket), strokeWidth = stroke, cap = StrokeCap.Square)
        // Bottom-left
        drawLine(color, Offset(left, bottom), Offset(left + bracket, bottom), strokeWidth = stroke, cap = StrokeCap.Square)
        drawLine(color, Offset(left, bottom), Offset(left, bottom - bracket), strokeWidth = stroke, cap = StrokeCap.Square)
        // Bottom-right
        drawLine(color, Offset(right, bottom), Offset(right - bracket, bottom), strokeWidth = stroke, cap = StrokeCap.Square)
        drawLine(color, Offset(right, bottom), Offset(right, bottom - bracket), strokeWidth = stroke, cap = StrokeCap.Square)
    }
}

@Composable
private fun QrCameraPreview(
    onCameraBound: (Camera?) -> Unit,
    onQr: (String) -> Unit,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val executor = remember { Executors.newSingleThreadExecutor() }
    val reader = remember { QRCodeReader() }
    var cameraProvider by remember { mutableStateOf<ProcessCameraProvider?>(null) }

    DisposableEffect(Unit) {
        onDispose {
            onCameraBound(null)
            runCatching { cameraProvider?.unbindAll() }
            executor.shutdown()
        }
    }

    AndroidView(
        modifier = Modifier.fillMaxSize(),
        factory = { ctx ->
            val pv = PreviewView(ctx)
            val future = ProcessCameraProvider.getInstance(ctx)
            future.addListener({
                val provider = runCatching { future.get() }.getOrNull() ?: return@addListener
                cameraProvider = provider
                val preview = Preview.Builder().build().also { it.surfaceProvider = pv.surfaceProvider }
                val analysis = ImageAnalysis.Builder()
                    .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                    .build()
                    .also { ia ->
                        ia.setAnalyzer(executor) { image ->
                            decodeQr(reader, image)?.let(onQr)
                            image.close()
                        }
                    }
                runCatching {
                    provider.unbindAll()
                    val cam = provider.bindToLifecycle(
                        lifecycleOwner,
                        CameraSelector.DEFAULT_BACK_CAMERA,
                        preview,
                        analysis,
                    )
                    onCameraBound(cam)
                }
            }, ContextCompat.getMainExecutor(context))
            pv
        },
    )
}

private val QR_DECODE_HINTS: Map<DecodeHintType, Any> = mapOf(
    DecodeHintType.TRY_HARDER to true,
    DecodeHintType.CHARACTER_SET to "UTF-8",
)

/**
 * Strips CameraX YUV_420_888 row-stride padding (e.g. 64-byte hardware-aligned rows or
 * `pixelStride > 1`) into a tight `width * height` luminance array for ZXing.
 */
internal fun extractTightLuminance(
    src: ByteArray,
    width: Int,
    height: Int,
    rowStride: Int,
    pixelStride: Int = 1,
): ByteArray {
    if (width <= 0 || height <= 0) return ByteArray(0)
    if (rowStride == width && pixelStride == 1 && src.size >= width * height) {
        return src
    }
    val out = ByteArray(width * height)
    for (row in 0 until height) {
        val srcRowStart = row * rowStride
        val dstRowStart = row * width
        if (srcRowStart >= src.size) break
        if (pixelStride == 1) {
            val avail = (src.size - srcRowStart).coerceIn(0, width)
            if (avail > 0) System.arraycopy(src, srcRowStart, out, dstRowStart, avail)
        } else {
            for (col in 0 until width) {
                val idx = srcRowStart + col * pixelStride
                if (idx in src.indices) out[dstRowStart + col] = src[idx]
            }
        }
    }
    return out
}

private fun decodeQr(reader: QRCodeReader, image: ImageProxy): String? {
    val plane = image.planes.firstOrNull() ?: return null
    val buf = plane.buffer
    val raw = ByteArray(buf.remaining())
    buf.get(raw)
    val tight = extractTightLuminance(
        src = raw,
        width = image.width,
        height = image.height,
        rowStride = plane.rowStride,
        pixelStride = plane.pixelStride,
    )
    if (tight.size < image.width * image.height) return null
    val source = PlanarYUVLuminanceSource(tight, image.width, image.height, 0, 0, image.width, image.height, false)
    return try {
        reader.decode(BinaryBitmap(HybridBinarizer(source)), QR_DECODE_HINTS).text
    } catch (_: Exception) {
        null
    } finally {
        reader.reset()
    }
}
