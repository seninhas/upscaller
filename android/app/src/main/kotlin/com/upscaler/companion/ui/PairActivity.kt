package com.upscaler.companion.ui

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import com.google.zxing.BinaryBitmap
import com.google.zxing.MultiFormatReader
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.upscaler.companion.data.PairingUri
import java.util.concurrent.Executors

/**
 * Pure-ZXing + CameraX QR scanner (no Google Play Services dependency) for scanning the
 * pairing QR shown by `upscaler-gui` or `upscaler serve`.
 */
class PairActivity : ComponentActivity() {
    private var hasPermission by mutableStateOf(false)
    private var statusText by mutableStateOf("ALIGN WITH PC PAIRING QR CODE")
    private val executor = Executors.newSingleThreadExecutor()
    private var scanned = false

    private val askCamera = registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        hasPermission = granted
        if (!granted) statusText = "CAMERA PERMISSION REQUIRED"
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        hasPermission = ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
        if (!hasPermission) askCamera.launch(Manifest.permission.CAMERA)

        setContent {
            UpscalerTheme {
                Box(modifier = Modifier.fillMaxSize().background(UpscalerColors.Bg)) {
                    if (hasPermission) {
                        CameraPreview { raw ->
                            val parsed = PairingUri.parse(raw)
                            if (parsed != null && !scanned) {
                                scanned = true
                                runOnUiThread {
                                    setResult(RESULT_OK, Intent().putExtra(EXTRA_PAIR_URI, raw))
                                    finish()
                                }
                            }
                        }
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
                                color = UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 11.sp,
                            )
                            if (!hasPermission) {
                                Button(
                                    modifier = Modifier.fillMaxWidth().height(40.dp),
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
                                modifier = Modifier.fillMaxWidth().height(40.dp),
                                shape = UpscalerRadii.Sharp,
                                border = BorderStroke(1.dp, UpscalerColors.Border),
                                colors = ButtonDefaults.outlinedButtonColors(
                                    containerColor = UpscalerColors.SurfaceAlt,
                                    contentColor = UpscalerColors.Text,
                                ),
                                onClick = { finish() },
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
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        executor.shutdown()
    }

    @Composable
    private fun CameraPreview(onQr: (String) -> Unit) {
        val reader = MultiFormatReader()
        AndroidView(
            modifier = Modifier.fillMaxSize(),
            factory = { ctx ->
                val pv = PreviewView(ctx)
                val future = ProcessCameraProvider.getInstance(ctx)
                future.addListener({
                    val provider = future.get()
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
                        provider.bindToLifecycle(this@PairActivity, CameraSelector.DEFAULT_BACK_CAMERA, preview, analysis)
                    }
                }, ContextCompat.getMainExecutor(ctx))
                pv
            }
        )
    }

    private fun decodeQr(reader: MultiFormatReader, image: ImageProxy): String? {
        val plane = image.planes.firstOrNull() ?: return null
        val buf = plane.buffer
        val data = ByteArray(buf.remaining())
        buf.get(data)
        val source = PlanarYUVLuminanceSource(data, image.width, image.height, 0, 0, image.width, image.height, false)
        return runCatching { reader.decodeWithState(BinaryBitmap(HybridBinarizer(source))).text }.getOrNull()
    }

    companion object {
        const val EXTRA_PAIR_URI = "pair_uri"
    }
}
