package com.upscaler.companion.ui

import android.Manifest
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageCapture
import androidx.camera.core.ImageCaptureException
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CheckboxDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.clipPath
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.Quad
import com.upscaler.companion.data.Scan
import com.upscaler.companion.data.Spot
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlin.math.min
import kotlin.math.roundToInt

/** Photographs old photos, one after the other, and sends them to the PC for repair. */
class ScanActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(
            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
        )
        super.onCreate(savedInstanceState)
        setContent {
            UpscalerTheme { ScanScreen(application as UpscalerApp, onClose = ::finish) }
        }
    }

    override fun onStart() {
        super.onStart()
        (application as UpscalerApp).onActivityStarted()
    }

    override fun onStop() {
        super.onStop()
        (application as UpscalerApp).onActivityStopped(isChangingConfigurations)
    }
}

/** A photo that was just taken: in full, as shown, and where the old photo is in it. */
private class Taken(val full: Bitmap, val shown: Bitmap, val corners: Quad, val found: Boolean)

@Composable
private fun ScanScreen(app: UpscalerApp, onClose: () -> Unit) {
    val scope = rememberCoroutineScope()
    var taken by remember { mutableStateOf<Taken?>(null) }
    var corners by remember { mutableStateOf(Quad.DEFAULT) }
    var busy by remember { mutableStateOf(false) }
    var faces by remember { mutableStateOf(false) }
    var sent by remember { mutableIntStateOf(0) }

    /** Runs off the screen's thread; what goes wrong is shown, and nothing is lost by it. */
    fun work(what: suspend () -> Unit) {
        if (busy) return
        busy = true
        scope.launch {
            try {
                what()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Toast.makeText(app, e.message ?: "That didn't work. Please try again.", Toast.LENGTH_LONG).show()
            } catch (_: OutOfMemoryError) {
                Toast.makeText(app, "This picture is too large for the phone's memory.", Toast.LENGTH_LONG).show()
            } finally {
                busy = false
            }
        }
    }

    fun look(read: () -> Bitmap) = work {
        val new = withContext(Dispatchers.Default) {
            val full = read()
            val shown = Scan.small(full, 2048)
            val quad = Scan.corners(shown)
            Taken(full, shown, quad ?: Quad.DEFAULT, quad != null)
        }
        corners = new.corners
        taken = new
    }

    val pick = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null) look { Scan.read(app, uri) }
    }
    BackHandler(enabled = taken != null) { if (!busy) taken = null }

    Column(Modifier.fillMaxSize().background(UpscalerColors.Bg).safeDrawingPadding()) {
        val now = taken
        if (now == null) {
            Camera(
                app = app,
                busy = busy,
                sent = sent,
                onPhoto = { image -> look { image.use { Scan.turn(it.toBitmap(), it.imageInfo.rotationDegrees) } } },
                onPick = { pick.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly)) },
                onClose = onClose,
                modifier = Modifier.weight(1f),
            )
        } else {
            CornerEditor(now.shown, corners, { corners = it }, Modifier.weight(1f).fillMaxWidth())
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    when {
                        !corners.isUsable -> "These corners cross each other. Drag them back to the corners of the photo."
                        now.found -> "Drag the corners if they are not right."
                        else -> "No edges found. Drag the corners to those of the photo."
                    },
                    color = if (corners.isUsable) UpscalerColors.Text else UpscalerColors.Warn,
                    fontSize = 13.sp,
                )
                val features by app.prefs.features.collectAsState()
                if (AppPrefs.FACES in features) {
                    Row(
                        modifier = Modifier.fillMaxWidth().toggleable(value = faces, role = Role.Checkbox, onValueChange = { faces = it }),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Checkbox(checked = faces, onCheckedChange = null, colors = CheckboxDefaults.colors(checkedColor = UpscalerColors.Accent))
                        Text("Repair faces. This can change how someone looks.", color = UpscalerColors.Text, fontSize = 12.sp)
                    }
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    CompactActionButton(label = "AGAIN", accent = false, enabled = !busy, onClick = { taken = null })
                    CompactActionButton(label = "TURN", accent = false, enabled = !busy, onClick = {
                        work {
                            val turned = withContext(Dispatchers.Default) { Taken(Scan.turn(now.full, 90), Scan.turn(now.shown, 90), corners.turned(), now.found) }
                            corners = turned.corners
                            taken = turned
                        }
                    })
                    CompactActionButton(label = if (busy) "ONE MOMENT…" else "SEND TO PC", accent = true, enabled = !busy && corners.isUsable, onClick = {
                        work {
                            app.sendScan(now.full, corners, faces && AppPrefs.FACES in features)
                            sent++
                            taken = null
                        }
                    })
                }
            }
        }
    }
}

@Composable
private fun Camera(
    app: UpscalerApp,
    busy: Boolean,
    sent: Int,
    onPhoto: (ImageProxy) -> Unit,
    onPick: () -> Unit,
    onClose: () -> Unit,
    modifier: Modifier,
) {
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    var allowed by remember { mutableStateOf(ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) }
    var asked by remember { mutableStateOf(false) }
    var ready by remember { mutableStateOf(false) }
    var problem by remember { mutableStateOf<String?>(null) }
    var taking by remember { mutableStateOf(false) }
    val capture = remember { ImageCapture.Builder().setCaptureMode(ImageCapture.CAPTURE_MODE_MAXIMIZE_QUALITY).setFlashMode(ImageCapture.FLASH_MODE_OFF).build() }
    val view = remember { PreviewView(context) }
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
        allowed = it
        asked = true
    }
    LaunchedEffect(Unit) { if (!allowed) ask.launch(Manifest.permission.CAMERA) }
    DisposableEffect(allowed) {
        var provider: ProcessCameraProvider? = null
        var gone = false
        if (allowed) {
            val coming = ProcessCameraProvider.getInstance(context)
            coming.addListener({
                if (gone) return@addListener
                try {
                    val preview = Preview.Builder().build().also { it.surfaceProvider = view.surfaceProvider }
                    provider = coming.get().apply {
                        unbindAll()
                        bindToLifecycle(owner, CameraSelector.DEFAULT_BACK_CAMERA, preview, capture)
                    }
                    ready = true
                } catch (_: Exception) {
                    problem = "The camera can't be used right now. You can choose a picture instead."
                }
            }, ContextCompat.getMainExecutor(context))
        }
        onDispose {
            gone = true
            ready = false
            runCatching { provider?.unbindAll() }
        }
    }

    Column(modifier.fillMaxWidth()) {
        Box(Modifier.weight(1f).fillMaxWidth(), contentAlignment = Alignment.Center) {
            if (allowed) AndroidView(factory = { view }, modifier = Modifier.fillMaxSize())
            val note = problem ?: if (!allowed && asked) "Allow the camera for this app in Android's settings, or choose a picture instead." else null
            note?.let { Text(it, color = UpscalerColors.Text, fontSize = 13.sp, modifier = Modifier.padding(24.dp)) }
        }
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Text(
                if (sent == 0) "Lay the photo on something plain, without glare, and take it from straight above. The PC repairs and enlarges it."
                else if (sent == 1) "1 photo on its way to your PC. Ready for the next." else "$sent photos on their way to your PC. Ready for the next.",
                color = UpscalerColors.Text,
                fontSize = 13.sp,
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                CompactActionButton(label = if (sent == 0) "CLOSE" else "DONE", accent = false, onClick = onClose)
                CompactActionButton(label = "CHOOSE PICTURE", accent = false, enabled = !busy && !taking, onClick = onPick)
                CompactActionButton(label = if (busy || taking) "ONE MOMENT…" else "TAKE PHOTO", accent = true, enabled = ready && !busy && !taking, onClick = {
                    taking = true
                    capture.takePicture(ContextCompat.getMainExecutor(context), object : ImageCapture.OnImageCapturedCallback() {
                        override fun onCaptureSuccess(image: ImageProxy) {
                            taking = false
                            onPhoto(image)
                        }

                        override fun onError(exception: ImageCaptureException) {
                            taking = false
                            Toast.makeText(app, "The photo could not be taken. Please try again.", Toast.LENGTH_LONG).show()
                        }
                    })
                })
            }
        }
    }
}

/** The picture with four corners to drag, and a magnifier, as the finger covers the corner. */
@Composable
private fun CornerEditor(picture: Bitmap, corners: Quad, onChange: (Quad) -> Unit, modifier: Modifier) {
    val image = remember(picture) { picture.asImageBitmap() }
    val current by rememberUpdatedState(corners)
    var held by remember { mutableStateOf<Int?>(null) }

    fun place(size: Size): Rect {
        val by = min(size.width / image.width, size.height / image.height)
        val (w, h) = image.width * by to image.height * by
        return Rect(Offset((size.width - w) / 2, (size.height - h) / 2), Size(w, h))
    }

    fun Rect.at(s: Spot) = Offset(left + s.x * width, top + s.y * height)

    Canvas(
        modifier
            .padding(16.dp)
            .semantics { contentDescription = "The photo with its four corners" }
            .pointerInput(picture) {
                val area = place(Size(size.width.toFloat(), size.height.toFloat()))
                detectDragGestures(
                    onDragStart = { at ->
                        held = (0..3).minBy { (area.at(current.corners[it]) - at).getDistance() }
                            .takeIf { (area.at(current.corners[it]) - at).getDistance() < 56.dp.toPx() }
                    },
                    onDragEnd = { held = null },
                    onDragCancel = { held = null },
                ) { change, by ->
                    val i = held ?: return@detectDragGestures
                    change.consume()
                    val c = current.corners[i]
                    onChange(current.with(i, Spot(c.x + by.x / area.width, c.y + by.y / area.height)))
                }
            },
    ) {
        val area = place(size)
        drawImage(image, dstOffset = IntOffset(area.left.roundToInt(), area.top.roundToInt()), dstSize = IntSize(area.width.roundToInt(), area.height.roundToInt()))
        val points = corners.corners.map { area.at(it) }
        val outline = Path().apply {
            moveTo(points[0].x, points[0].y)
            points.drop(1).forEach { lineTo(it.x, it.y) }
            close()
        }
        val colour = if (corners.isUsable) UpscalerColors.Accent else UpscalerColors.Warn
        drawPath(outline, colour, style = Stroke(2.dp.toPx()))
        points.forEachIndexed { i, p ->
            drawCircle(Color.Black.copy(alpha = 0.35f), 13.dp.toPx(), p)
            drawCircle(colour, 13.dp.toPx(), p, style = Stroke((if (i == held) 4 else 2).dp.toPx()))
        }
        held?.let { i ->
            val radius = 52.dp.toPx()
            val spot = corners.corners[i]
            // On the other side of the picture from the finger.
            val centre = Offset(if (points[i].x < size.width / 2) size.width - radius else radius, radius)
            val span = min(image.width, image.height) / 8
            val from = Offset(spot.x * image.width, spot.y * image.height)
            clipPath(Path().apply { addOval(Rect(centre, radius)) }) {
                drawRect(Color.Black, centre - Offset(radius, radius), Size(2 * radius, 2 * radius))
                val by = 2 * radius / span
                drawImage(
                    image,
                    dstOffset = IntOffset((centre.x - from.x * by).roundToInt(), (centre.y - from.y * by).roundToInt()),
                    dstSize = IntSize((image.width * by).roundToInt(), (image.height * by).roundToInt()),
                )
            }
            drawCircle(colour, radius, centre, style = Stroke(2.dp.toPx()))
            drawLine(colour, centre - Offset(10.dp.toPx(), 0f), centre + Offset(10.dp.toPx(), 0f), 1.dp.toPx())
            drawLine(colour, centre - Offset(0f, 10.dp.toPx()), centre + Offset(0f, 10.dp.toPx()), 1.dp.toPx())
        }
    }
}
