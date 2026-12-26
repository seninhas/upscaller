package com.upscaler.companion.ui

import android.net.Uri
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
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
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import coil.compose.AsyncImage
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.FinishScale
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.MakeKind
import com.upscaler.companion.data.MakeRequest
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PictureShape
import com.upscaler.companion.data.Wish
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import java.io.File

/** As many characters as the PC takes (`MAX_PROMPT` in make.rs). */
private const val MAX_PROMPT = 4000

/** Asks the PC to create a picture, photo edit (with optional mask), animated photo, or video clip. */
@Composable
fun CreateScreen(app: UpscalerApp, onBack: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val features by app.prefs.features.collectAsState()

    val supportsClip = AppPrefs.MAKE_CLIP in features
    val supportsMask = AppPrefs.MAKE_MASK in features
    val supportsFinish = AppPrefs.FINISH in features
    val supportsFaces = AppPrefs.FACES in features

    var kind by rememberSaveable { mutableStateOf(MakeKind.PICTURE) }
    var prompt by rememberSaveable { mutableStateOf("") }
    var shape by rememberSaveable { mutableStateOf(PictureShape.SQUARE) }
    var best by rememberSaveable { mutableStateOf(false) }
    var duration by rememberSaveable { mutableIntStateOf(3) }
    var photo by rememberSaveable { mutableStateOf<Uri?>(null) }
    var maskPath by rememberSaveable { mutableStateOf<String?>(null) }
    var maskStrokes by rememberSaveable(stateSaver = Saver<List<MaskStroke>, ArrayList<FloatArray>>({ packStrokes(it) }, ::unpackStrokes)) {
        mutableStateOf(emptyList())
    }
    var painting by remember { mutableStateOf(false) }
    val scroll = rememberScrollState()
    val screen = LocalLifecycleOwner.current.lifecycle
    var finishScale by rememberSaveable { mutableStateOf(FinishScale.OFF) }
    var finishSmooth by rememberSaveable { mutableStateOf(false) }
    var finishFaces by rememberSaveable { mutableStateOf(false) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    var submittedMaskPath by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(supportsClip) {
        if (!supportsClip && kind.isVideo) {
            kind = MakeKind.PICTURE
        }
    }

    fun clearMask() {
        maskPath?.let { path ->
            if (path != submittedMaskPath) runCatching { File(path).delete() }
        }
        maskPath = null
        maskStrokes = emptyList()
    }

    DisposableEffect(Unit) {
        onDispose {
            // Android may close the screen in the background and bring it back later, with its mask.
            if (!screen.currentState.isAtLeast(Lifecycle.State.STARTED)) return@onDispose
            maskPath?.let { path ->
                if (path != submittedMaskPath) runCatching { File(path).delete() }
            }
        }
    }

    val pick = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null) {
            if (uri != photo) clearMask()
            photo = uri
        }
    }

    fun choosePhoto() = pick.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))

    fun send() {
        // Without its mask, the whole photo would be changed.
        if (kind == MakeKind.EDIT && maskPath?.let { File(it).isFile } == false) {
            clearMask()
            error = "The painted mask is gone. Paint it again, or create without one to change the whole photo."
            return
        }
        busy = true
        error = null
        scope.launch {
            try {
                val staged = photo?.takeIf { kind.needsPhoto }?.let { MediaStager.stageUri(context, it, IngestMode.QUEUE, Wish()) }
                val activeMaskFile = maskPath
                    ?.takeIf { kind == MakeKind.EDIT && supportsMask && staged != null }
                    ?.let(::File)
                    ?.takeIf { it.isFile }
                val request = MakeRequest(
                    prompt = prompt.trim(),
                    shape = shape,
                    best = best,
                    photo = staged != null,
                    kind = kind,
                    duration = if (kind.isVideo) duration else 3,
                    mask = activeMaskFile != null,
                    finishScale = if (supportsFinish) finishScale else FinishScale.OFF,
                    finishSmooth = supportsFinish && kind.isVideo && finishSmooth,
                    finishFaces = supportsFinish && supportsFaces && finishFaces,
                )
                submittedMaskPath = activeMaskFile?.absolutePath
                app.queueMake(request, staged, activeMaskFile)
                Toast.makeText(context, "Sent to ${app.vault.current().pcName}", Toast.LENGTH_SHORT).show()
                onBack()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                submittedMaskPath = null
                error = e.message ?: "That didn't work"
                busy = false
            }
        }
    }

    val chosenPhoto = photo
    if (painting && chosenPhoto != null) {
        MaskBrushScreen(
            photoUri = chosenPhoto,
            initialStrokes = maskStrokes,
            onDismiss = { painting = false },
            onApply = { file, strokes ->
                maskPath?.let { old -> if (old != file.absolutePath) runCatching { File(old).delete() } }
                maskPath = file.absolutePath
                maskStrokes = strokes
                painting = false
            },
        )
        return
    }

    Scaffold(
        containerColor = UpscalerColors.Bg,
        topBar = { UpscalerTopBar(title = "Create", onBack = onBack) },
    ) { pad ->
        Column(
            Modifier
                .fillMaxSize()
                .padding(pad)
                .imePadding()
                .verticalScroll(scroll)
                .padding(14.dp)
                .navigationBarsPadding(),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            val modeChoices = if (supportsClip) {
                listOf(
                    MakeKind.PICTURE to "PICTURE",
                    MakeKind.EDIT to "EDIT",
                    MakeKind.ANIMATE to "ANIMATE",
                    MakeKind.CLIP to "CLIP",
                )
            } else {
                listOf(
                    MakeKind.PICTURE to "PICTURE",
                    MakeKind.EDIT to "EDIT",
                )
            }
            Segments(modeChoices, kind) { kind = it }

            if (kind.needsPhoto) {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 150.dp, max = 300.dp)
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Panel)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .clickable(enabled = !busy, role = Role.Button, onClickLabel = "Choose a photo") { choosePhoto() },
                        contentAlignment = Alignment.Center,
                    ) {
                        if (chosenPhoto == null) {
                            Text(
                                text = "CHOOSE A PHOTO",
                                color = UpscalerColors.Text,
                                fontFamily = FontFamily.Monospace,
                                fontWeight = FontWeight.SemiBold,
                                fontSize = 12.sp,
                            )
                        } else {
                            AsyncImage(
                                model = chosenPhoto,
                                contentDescription = "Selected photo. Tap to choose another",
                                contentScale = ContentScale.Fit,
                                modifier = Modifier.fillMaxWidth(),
                            )
                        }
                    }

                    if (kind == MakeKind.EDIT && supportsMask && chosenPhoto != null) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            CompactActionButton(
                                label = when {
                                    maskPath == null -> "PAINT MASK"
                                    maskStrokes.isEmpty() -> "REPAINT MASK"
                                    else -> "EDIT MASK"
                                },
                                accent = maskPath == null,
                                enabled = !busy,
                                onClick = { painting = true },
                            )
                            if (maskPath != null) {
                                StatusTag(text = "MASK ACTIVE", color = UpscalerColors.Accent, dot = true)
                                Box(
                                    modifier = Modifier
                                        .size(28.dp)
                                        .clip(UpscalerRadii.Sharp)
                                        .background(UpscalerColors.SurfaceAlt)
                                        .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                                        .clickable(enabled = !busy, role = Role.Button, onClickLabel = "Clear mask") { clearMask() },
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        imageVector = Icons.Default.Close,
                                        contentDescription = "Clear mask",
                                        tint = UpscalerColors.Text,
                                        modifier = Modifier.size(15.dp),
                                    )
                                }
                            }
                        }
                    }
                }
            }

            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                SectionHeader(
                    when (kind) {
                        MakeKind.PICTURE -> "WHAT DO YOU WANT TO SEE?"
                        MakeKind.EDIT -> "WHAT SHOULD CHANGE?"
                        MakeKind.ANIMATE -> "HOW SHOULD IT MOVE?"
                        MakeKind.CLIP -> "DESCRIBE THE CLIP"
                    }
                )
                OutlinedTextField(
                    value = prompt,
                    onValueChange = { prompt = it.take(MAX_PROMPT) },
                    enabled = !busy,
                    minLines = 4,
                    maxLines = 10,
                    placeholder = {
                        Text(
                            text = when (kind) {
                                MakeKind.PICTURE -> "A small red lighthouse on a cliff at dusk, waves below"
                                MakeKind.EDIT -> "Make it a snowy winter evening"
                                MakeKind.ANIMATE -> "Gentle ocean waves rolling in, clouds drifting across the sky"
                                MakeKind.CLIP -> "Slow drone shot gliding over a misty pine forest at sunrise"
                            },
                            color = UpscalerColors.Weak,
                            fontSize = 14.sp,
                        )
                    },
                    textStyle = TextStyle(color = UpscalerColors.Text, fontSize = 15.sp),
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
                    shape = UpscalerRadii.Sharp,
                    colors = upscalerTextFieldColors(containerColor = UpscalerColors.Panel),
                    modifier = Modifier.fillMaxWidth(),
                )
            }

            if (kind.isVideo) {
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    SectionHeader("LENGTH")
                    Segments(
                        all = listOf(2 to "2S", 3 to "3S", 5 to "5S"),
                        selected = duration,
                        onSelect = { duration = it },
                    )
                }
            }

            if (kind == MakeKind.PICTURE || kind == MakeKind.CLIP) {
                ChoiceButton(
                    text = "SHAPE · ${shape.label.uppercase()}",
                    all = PictureShape.entries,
                    chosen = shape,
                    label = PictureShape::label,
                    usual = shape == PictureShape.SQUARE,
                    modifier = Modifier.fillMaxWidth(),
                ) { shape = it }
            }

            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Segments(listOf(false to "FAST", true to "BEST"), best) { best = it }
                Text(
                    text = when {
                        best && kind.isVideo -> "Takes longer to render, for richer motion and detail."
                        best -> "Takes several times as long, for a little more detail."
                        kind.isVideo -> "Faster clip rendering on your GPU."
                        else -> "Good for most pictures."
                    },
                    color = UpscalerColors.Weak,
                    fontSize = 12.sp,
                )
            }

            if (supportsFinish) {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    SectionHeader("FINISH")
                    val finishChoices = if (kind.isVideo) {
                        listOf(
                            FinishScale.OFF to "RAW",
                            FinishScale.HD to "1080P AI",
                            FinishScale.UHD4K to "4K AI",
                        )
                    } else {
                        listOf(
                            FinishScale.OFF to "RAW",
                            FinishScale.HD to "2× AI",
                            FinishScale.UHD4K to "4K AI",
                        )
                    }
                    Segments(finishChoices, finishScale) { finishScale = it }

                    if (kind.isVideo) {
                        UpscalerSwitchRow(
                            title = "SMOOTH 2× FPS",
                            text = "Double frame rate with AI motion interpolation after rendering.",
                            checked = finishSmooth,
                            enabled = !busy,
                            onChange = { finishSmooth = it },
                        )
                    }

                    if (supportsFaces) {
                        UpscalerSwitchRow(
                            title = "RESTORE FACES",
                            text = "Sharpen and restore faces after generation.",
                            checked = finishFaces,
                            enabled = !busy,
                            onChange = { finishFaces = it },
                        )
                    }
                }
            }

            error?.let { Text(it, color = UpscalerColors.Bad, fontSize = 13.sp) }
            Button(
                onClick = ::send,
                enabled = !busy && prompt.isNotBlank() && (!kind.needsPhoto || photo != null),
                shape = UpscalerRadii.Sharp,
                colors = ButtonDefaults.buttonColors(
                    containerColor = UpscalerColors.Accent,
                    contentColor = UpscalerColors.OnAccent,
                    disabledContainerColor = UpscalerColors.AccentSoft,
                    disabledContentColor = UpscalerColors.Weak,
                ),
                modifier = Modifier
                    .fillMaxWidth()
                    .height(46.dp),
            ) {
                Text(
                    text = if (busy) "ONE MOMENT…" else "CREATE",
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    fontSize = 13.sp,
                )
            }
            Text(
                text = "Your PC makes it with Cubiculum. You get a notification when it is ready, and it is then in your Library.",
                color = UpscalerColors.Weak,
                fontSize = 12.sp,
                lineHeight = 16.sp,
            )
        }
    }
}
