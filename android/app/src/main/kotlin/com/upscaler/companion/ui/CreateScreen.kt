package com.upscaler.companion.ui

import android.net.Uri
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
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
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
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
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import coil.compose.AsyncImage
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.CubiculumModelChoice
import com.upscaler.companion.data.CubiculumModelsResponse
import com.upscaler.companion.data.FilmSpot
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
private const val MAX_REFS = 4

private enum class CreateModeTab { PICTURE, EDIT, ANIMATE, CLIP, FILMS }

/** Inserts `@N ` directly at the current [TextFieldValue] cursor position (bounded by [maxLength]). */
internal fun insertRefChipAtCursor(
    current: TextFieldValue,
    refIndex: Int,
    maxLength: Int = MAX_PROMPT,
): TextFieldValue {
    val token = "@$refIndex "
    val start = current.selection.min.coerceIn(0, current.text.length)
    val end = current.selection.max.coerceIn(start, current.text.length)
    val prefix = current.text.substring(0, start)
    val suffix = current.text.substring(end)
    val combined = (prefix + token + suffix).take(maxLength)
    val cursor = (start + token.length).coerceAtMost(combined.length)
    return TextFieldValue(text = combined, selection = TextRange(cursor))
}

private val StringListSaver = Saver<List<String>, ArrayList<String>>(
    save = { ArrayList(it) },
    restore = { it.toList() },
)

private val StringMapSaver = Saver<Map<String, String>, ArrayList<String>>(
    save = { map -> ArrayList(map.entries.map { "${it.key}=${it.value}" }) },
    restore = { list ->
        list.mapNotNull { entry ->
            val idx = entry.indexOf('=')
            if (idx > 0) entry.substring(0, idx) to entry.substring(idx + 1) else null
        }.toMap()
    },
)

/** Asks the PC to create a picture, photo edit (with optional mask), animated photo, or video clip. */
@Composable
fun CreateScreen(
    app: UpscalerApp,
    onBack: () -> Unit,
    hasBottomBar: Boolean = false,
    bottomBar: @Composable () -> Unit = {},
) {
    val context = LocalContext.current
    val haptic = LocalHapticFeedback.current
    val scope = rememberCoroutineScope()
    val cfg by app.vault.config.collectAsState()
    val features by app.prefs.features.collectAsState()

    val supportsClip = AppPrefs.MAKE_CLIP in features
    val supportsMask = AppPrefs.MAKE_MASK in features
    val supportsFinish = AppPrefs.FINISH in features
    val supportsFaces = AppPrefs.FACES in features
    val supportsModels = AppPrefs.CUBICULUM_MODELS in features
    val supportsRefs = AppPrefs.MAKE_REFS in features
    val supportsUrl = AppPrefs.MAKE_URL in features
    val supportsFilms = AppPrefs.CUBICULUM_FILMS in features

    var activeTab by rememberSaveable { mutableStateOf(CreateModeTab.PICTURE) }
    val kind = when (activeTab) {
        CreateModeTab.PICTURE -> MakeKind.PICTURE
        CreateModeTab.EDIT -> MakeKind.EDIT
        CreateModeTab.ANIMATE -> MakeKind.ANIMATE
        CreateModeTab.CLIP -> MakeKind.CLIP
        CreateModeTab.FILMS -> MakeKind.PICTURE
    }
    var promptField by rememberSaveable(stateSaver = TextFieldValue.Saver) { mutableStateOf(TextFieldValue("")) }
    var pcOnline by remember { mutableStateOf(false) }
    var shape by rememberSaveable { mutableStateOf(PictureShape.SQUARE) }
    var best by rememberSaveable { mutableStateOf(false) }
    var duration by rememberSaveable { mutableIntStateOf(3) }
    var photo by rememberSaveable { mutableStateOf<Uri?>(null) }
    var useSourceUrl by rememberSaveable { mutableStateOf(false) }
    var sourceUrlText by rememberSaveable { mutableStateOf("") }
    var maskPath by rememberSaveable { mutableStateOf<String?>(null) }
    var maskStrokes by rememberSaveable(stateSaver = Saver<List<MaskStroke>, ArrayList<FloatArray>>({ packStrokes(it) }, ::unpackStrokes)) {
        mutableStateOf(emptyList())
    }
    var refPaths by rememberSaveable(stateSaver = StringListSaver) { mutableStateOf(emptyList()) }
    var models by remember { mutableStateOf<CubiculumModelsResponse?>(null) }
    var modelOverrides by rememberSaveable(stateSaver = StringMapSaver) { mutableStateOf(emptyMap()) }
    var painting by rememberSaveable { mutableStateOf(false) }

    // Hoisted FilmDeck touch-up mask state (survives rotation & renders above Scaffold -> single top bar).
    var filmTouchUpPhotoPath by rememberSaveable { mutableStateOf<String?>(null) }
    var filmTouchUpWorkId by rememberSaveable { mutableStateOf<String?>(null) }
    var filmTouchUpFilmId by rememberSaveable { mutableStateOf<String?>(null) }
    var filmTouchUpShotId by rememberSaveable { mutableStateOf<String?>(null) }
    var filmTouchUpShotIndex by rememberSaveable { mutableIntStateOf(0) }
    var filmTouchUpPrompt by rememberSaveable { mutableStateOf("") }
    var pendingFilmMaskPath by rememberSaveable { mutableStateOf<String?>(null) }
    var filmRefreshTick by remember { mutableIntStateOf(0) }

    val scroll = rememberScrollState()
    val screen = LocalLifecycleOwner.current.lifecycle
    var finishScale by rememberSaveable { mutableStateOf(FinishScale.OFF) }
    var finishSmooth by rememberSaveable { mutableStateOf(false) }
    var finishFaces by rememberSaveable { mutableStateOf(false) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    var submittedMaskPath by remember { mutableStateOf<String?>(null) }
    var submittedRefPaths by remember { mutableStateOf<Set<String>>(emptySet()) }

    LaunchedEffect(supportsClip, supportsFilms) {
        if (!supportsClip && (activeTab == CreateModeTab.ANIMATE || activeTab == CreateModeTab.CLIP)) {
            activeTab = CreateModeTab.PICTURE
        }
        if (!supportsFilms && activeTab == CreateModeTab.FILMS) {
            activeTab = CreateModeTab.PICTURE
        }
    }

    LaunchedEffect(cfg.lanHost, cfg.tailscaleHost, cfg.port, cfg.token, cfg.spkiSha256) {
        pcOnline = cfg.isPaired && (app.router.resolve(cfg) != null || app.api.ping(cfg))
    }

    LaunchedEffect(supportsUrl) {
        if (!supportsUrl) {
            useSourceUrl = false
        }
    }

    LaunchedEffect(supportsModels, cfg.lanHost, cfg.tailscaleHost, cfg.port, cfg.token, cfg.spkiSha256) {
        if (!supportsModels) {
            models = null
            return@LaunchedEffect
        }
        if (cfg.isPaired) {
            app.router.resolve(cfg)
            models = runCatching { app.api.cubiculumModels(app.vault.current()) }.getOrNull()
        }
    }

    fun clearMask() {
        maskPath?.let { path ->
            if (path != submittedMaskPath) runCatching { File(path).delete() }
        }
        maskPath = null
        maskStrokes = emptyList()
    }

    fun removeRef(index: Int) {
        val path = refPaths.getOrNull(index) ?: return
        if (path !in submittedRefPaths) runCatching { File(path).delete() }
        refPaths = refPaths.toMutableList().apply { removeAt(index) }
    }

    DisposableEffect(Unit) {
        onDispose {
            // Android may close the screen in the background and bring it back later, with its staged files.
            if (!screen.currentState.isAtLeast(Lifecycle.State.STARTED)) return@onDispose
            maskPath?.let { path ->
                if (path != submittedMaskPath) runCatching { File(path).delete() }
            }
            refPaths.forEach { path ->
                if (path !in submittedRefPaths) runCatching { File(path).delete() }
            }
        }
    }

    val pick = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null) {
            if (uri != photo) clearMask()
            photo = uri
        }
    }

    val pickRef = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null && refPaths.size < MAX_REFS) {
            scope.launch {
                try {
                    val stagedRef = MediaStager.stageRefUri(context, uri)
                    if (refPaths.size < MAX_REFS) {
                        refPaths = refPaths + stagedRef.absolutePath
                    } else {
                        runCatching { stagedRef.delete() }
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    error = e.message ?: "Could not add reference photo"
                }
            }
        }
    }

    fun choosePhoto() = pick.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
    fun addRefPhoto() = pickRef.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))

    val selectableModels = models?.selectableFor(kind).orEmpty()
    val activeModelId = modelOverrides[kind.wire]?.takeIf { id -> selectableModels.any { it.id == id } }
    val remoteUrlMode = kind.needsPhoto && supportsUrl && useSourceUrl
    val trimmedSourceUrl = sourceUrlText.trim()
    val hasValidSourceUrl = remoteUrlMode &&
        (trimmedSourceUrl.startsWith("https://", ignoreCase = true) || trimmedSourceUrl.startsWith("http://", ignoreCase = true)) &&
        trimmedSourceUrl.length > 10 &&
        !trimmedSourceUrl.any { it.isWhitespace() }

    fun send() {
        // Without its mask, the whole photo would be changed.
        if (kind == MakeKind.EDIT && !remoteUrlMode && maskPath?.let { File(it).isFile } == false) {
            clearMask()
            error = "The painted mask is gone. Paint it again, or create without one to change the whole photo."
            return
        }
        val refsAllowed = supportsRefs && (kind == MakeKind.PICTURE || kind == MakeKind.EDIT)
        val activeRefFiles = if (refsAllowed) refPaths.map(::File).filter { it.isFile }.take(MAX_REFS) else emptyList()
        if (refsAllowed && activeRefFiles.size != refPaths.size) {
            refPaths = activeRefFiles.map { it.absolutePath }
            error = "A staged reference photo is missing. Add it again or tap Create to continue."
            return
        }
        busy = true
        error = null
        scope.launch {
            try {
                val staged = if (kind.needsPhoto && !remoteUrlMode) {
                    photo?.let { MediaStager.stageUri(context, it, IngestMode.QUEUE, Wish()) }
                } else {
                    null
                }
                val activeMaskFile = maskPath
                    ?.takeIf { kind == MakeKind.EDIT && supportsMask && staged != null }
                    ?.let(::File)
                    ?.takeIf { it.isFile }
                val activeSourceUrl = trimmedSourceUrl.takeIf { remoteUrlMode && hasValidSourceUrl }
                val request = MakeRequest(
                    prompt = promptField.text.trim(),
                    shape = shape,
                    best = best,
                    photo = staged != null,
                    kind = kind,
                    duration = if (kind.isVideo) duration else 3,
                    mask = activeMaskFile != null,
                    finishScale = if (supportsFinish) finishScale else FinishScale.OFF,
                    finishSmooth = supportsFinish && kind.isVideo && finishSmooth,
                    finishFaces = supportsFinish && supportsFaces && finishFaces,
                    sourceUrl = activeSourceUrl,
                    refCount = activeRefFiles.size,
                    modelOverride = activeModelId,
                )
                submittedMaskPath = activeMaskFile?.absolutePath
                submittedRefPaths = activeRefFiles.map { it.absolutePath }.toSet()
                app.queueMake(request, staged, activeMaskFile, activeRefFiles)
                Toast.makeText(context, "Sent to ${app.vault.current().pcName}", Toast.LENGTH_SHORT).show()
                onBack()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                submittedMaskPath = null
                submittedRefPaths = emptySet()
                error = e.message ?: "That didn't work"
                busy = false
            }
        }
    }

    val activeFilmPhoto = filmTouchUpPhotoPath?.let(::File)?.takeIf { it.isFile }
    val activeFilmWorkId = filmTouchUpWorkId
    if (activeFilmPhoto != null && activeFilmWorkId != null) {
        MaskBrushScreen(
            photoUri = Uri.fromFile(activeFilmPhoto),
            app = app,
            sourceWorkId = activeFilmWorkId,
            online = pcOnline,
            onDismiss = { filmTouchUpPhotoPath = null },
            onApply = { maskFile, _ ->
                filmTouchUpPhotoPath = null
                pendingFilmMaskPath = maskFile.absolutePath
            },
        )
        return
    }

    val chosenPhoto = photo
    if (painting && chosenPhoto != null) {
        MaskBrushScreen(
            photoUri = chosenPhoto,
            initialStrokes = maskStrokes,
            app = app,
            online = pcOnline,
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

    val queuedMaskFile = pendingFilmMaskPath?.let(::File)?.takeIf { it.isFile }
    val queuedFilmId = filmTouchUpFilmId
    val queuedShotId = filmTouchUpShotId
    val queuedWorkId = filmTouchUpWorkId
    if (queuedMaskFile != null && queuedFilmId != null && queuedShotId != null && queuedWorkId != null) {
        AlertDialog(
            onDismissRequest = {
                runCatching { queuedMaskFile.delete() }
                pendingFilmMaskPath = null
            },
            containerColor = UpscalerColors.Panel,
            titleContentColor = UpscalerColors.Text,
            textContentColor = UpscalerColors.Weak,
            title = {
                Text(
                    text = "TOUCH UP SHOT ${filmTouchUpShotIndex + 1}",
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    fontSize = 14.sp,
                )
            },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        text = "Mask will be sent directly against work $queuedWorkId on PC (zero photo re-upload).",
                        color = UpscalerColors.Weak,
                        fontSize = 12.sp,
                    )
                    OutlinedTextField(
                        value = filmTouchUpPrompt,
                        onValueChange = { filmTouchUpPrompt = it.take(MAX_PROMPT) },
                        minLines = 2,
                        maxLines = 5,
                        placeholder = { Text("Describe the masked edit…", color = UpscalerColors.Weak) },
                        textStyle = TextStyle(color = UpscalerColors.Text, fontSize = 14.sp),
                        shape = UpscalerRadii.Sharp,
                        colors = upscalerTextFieldColors(containerColor = UpscalerColors.Bg),
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            },
            confirmButton = {
                TextButton(
                    enabled = filmTouchUpPrompt.isNotBlank(),
                    onClick = {
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        val promptText = filmTouchUpPrompt.trim()
                        val stagedMask = queuedMaskFile
                        pendingFilmMaskPath = null
                        scope.launch {
                            try {
                                val req = MakeRequest(
                                    prompt = promptText,
                                    kind = MakeKind.EDIT,
                                    photo = false,
                                    mask = true,
                                    sourceWorkId = queuedWorkId,
                                    filmSpot = FilmSpot(filmId = queuedFilmId, shotId = queuedShotId),
                                )
                                app.queueMake(
                                    request = req,
                                    staged = null,
                                    maskFile = stagedMask,
                                )
                                Toast.makeText(context, "Mask touch-up queued on PC", Toast.LENGTH_SHORT).show()
                                filmRefreshTick++
                            } catch (e: CancellationException) {
                                throw e
                            } catch (e: Exception) {
                                runCatching { stagedMask.delete() }
                                Toast.makeText(context, e.message ?: "Could not queue touch-up", Toast.LENGTH_LONG).show()
                            }
                        }
                    },
                ) {
                    Text("QUEUE EDIT", color = UpscalerColors.Accent, fontFamily = FontFamily.Monospace, fontWeight = FontWeight.Bold)
                }
            },
            dismissButton = {
                TextButton(
                    onClick = {
                        runCatching { queuedMaskFile.delete() }
                        pendingFilmMaskPath = null
                    },
                ) {
                    Text("CANCEL", color = UpscalerColors.Text, fontFamily = FontFamily.Monospace)
                }
            },
        )
    }

    Scaffold(
        containerColor = UpscalerColors.Bg,
        topBar = { UpscalerTopBar(title = "Create", onBack = onBack) },
        bottomBar = bottomBar,
    ) { pad ->
        val modeChoices = buildList {
            add(CreateModeTab.PICTURE to "PICTURE")
            add(CreateModeTab.EDIT to "EDIT")
            if (supportsClip) {
                add(CreateModeTab.ANIMATE to "ANIMATE")
                add(CreateModeTab.CLIP to "CLIP")
            }
            if (supportsFilms) {
                add(CreateModeTab.FILMS to "FILMS")
            }
        }

        if (activeTab == CreateModeTab.FILMS && supportsFilms) {
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .padding(pad),
            ) {
                Box(Modifier.fillMaxWidth().padding(start = 14.dp, end = 14.dp, top = 14.dp)) {
                    ScrollableSegments(modeChoices, activeTab) { activeTab = it }
                }
                FilmDeck(
                    app = app,
                    modifier = Modifier.fillMaxWidth().weight(1f),
                    hasBottomBar = hasBottomBar,
                    externalRefreshTick = filmRefreshTick,
                    onOpenMaskBrush = { req ->
                        filmTouchUpFilmId = req.filmId
                        filmTouchUpShotId = req.shotId
                        filmTouchUpShotIndex = req.shotIndex
                        filmTouchUpPrompt = req.picturePrompt
                        filmTouchUpWorkId = req.workId
                        filmTouchUpPhotoPath = req.stillPath
                    },
                )
            }
            return@Scaffold
        }

        Column(
            Modifier
                .fillMaxSize()
                .padding(pad)
                .imePadding()
                .verticalScroll(scroll)
                .padding(14.dp)
                .then(if (hasBottomBar) Modifier else Modifier.navigationBarsPadding()),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            ScrollableSegments(modeChoices, activeTab) { activeTab = it }

            if (supportsModels && selectableModels.isNotEmpty()) {
                val defaultModel = selectableModels.firstOrNull { it.isDefault }
                val chosenModel = selectableModels.firstOrNull { it.id == activeModelId }
                val autoLabel = if (defaultModel != null) "Auto (${defaultModel.label})" else "Auto (Default)"
                ChoiceButton(
                    text = "MODEL · ${(chosenModel?.label ?: autoLabel).uppercase()}",
                    all = listOf<CubiculumModelChoice?>(null) + selectableModels,
                    chosen = chosenModel,
                    label = { choice ->
                        when {
                            choice == null -> autoLabel
                            choice.isDefault -> "${choice.label} (Default)"
                            else -> choice.label
                        }
                    },
                    usual = chosenModel == null,
                    modifier = Modifier.fillMaxWidth(),
                ) { picked ->
                    modelOverrides = if (picked == null) {
                        modelOverrides - kind.wire
                    } else {
                        modelOverrides + (kind.wire to picked.id)
                    }
                }
            }

            if (kind.needsPhoto) {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (supportsUrl) {
                        Segments(
                            all = listOf(false to "GALLERY PHOTO", true to "WEB URL"),
                            selected = useSourceUrl,
                            onSelect = { useSourceUrl = it },
                        )
                    }

                    if (remoteUrlMode) {
                        OutlinedTextField(
                            value = sourceUrlText,
                            onValueChange = { sourceUrlText = it.take(2048) },
                            enabled = !busy,
                            singleLine = true,
                            placeholder = {
                                Text(
                                    text = "https://example.com/photo.jpg",
                                    color = UpscalerColors.Weak,
                                    fontSize = 14.sp,
                                )
                            },
                            textStyle = TextStyle(color = UpscalerColors.Text, fontFamily = FontFamily.Monospace, fontSize = 13.sp),
                            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri),
                            shape = UpscalerRadii.Sharp,
                            colors = upscalerTextFieldColors(containerColor = UpscalerColors.Panel),
                            modifier = Modifier.fillMaxWidth(),
                        )
                        Text(
                            text = "Your PC downloads and normalizes the URL directly before rendering.",
                            color = UpscalerColors.Weak,
                            fontSize = 12.sp,
                        )
                    } else {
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
                                            .size(40.dp)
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
                                            modifier = Modifier.size(16.dp),
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if (supportsRefs && (kind == MakeKind.PICTURE || kind == MakeKind.EDIT)) {
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    SectionHeader("REFERENCES (@1–@4)")
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        refPaths.forEachIndexed { idx, path ->
                            Box(
                                modifier = Modifier
                                    .size(84.dp)
                                    .clip(UpscalerRadii.Sharp)
                                    .background(UpscalerColors.Panel)
                                    .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp),
                            ) {
                                AsyncImage(
                                    model = File(path),
                                    contentDescription = "Reference @${idx + 1}",
                                    contentScale = ContentScale.Crop,
                                    modifier = Modifier.fillMaxSize(),
                                )
                                Box(
                                    modifier = Modifier
                                        .align(Alignment.TopStart)
                                        .padding(4.dp)
                                        .clip(UpscalerRadii.InnerSegment)
                                        .background(UpscalerColors.Accent)
                                        .padding(horizontal = 4.dp, vertical = 1.dp),
                                ) {
                                    Text(
                                        text = "@${idx + 1}",
                                        color = UpscalerColors.OnAccent,
                                        fontFamily = FontFamily.Monospace,
                                        fontWeight = FontWeight.Bold,
                                        fontSize = 10.sp,
                                    )
                                }
                                // 40dp comfortable touch hitbox wrapping the crisp compact remove badge
                                Box(
                                    modifier = Modifier
                                        .align(Alignment.TopEnd)
                                        .size(40.dp)
                                        .clickable(enabled = !busy, role = Role.Button, onClickLabel = "Remove reference @${idx + 1}") { removeRef(idx) },
                                    contentAlignment = Alignment.TopEnd,
                                ) {
                                    Box(
                                        modifier = Modifier
                                            .padding(4.dp)
                                            .size(22.dp)
                                            .clip(UpscalerRadii.InnerSegment)
                                            .background(UpscalerColors.Bg.copy(alpha = 0.88f))
                                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.InnerSegment),
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        Icon(
                                            imageVector = Icons.Default.Close,
                                            contentDescription = "Remove reference @${idx + 1}",
                                            tint = UpscalerColors.Text,
                                            modifier = Modifier.size(13.dp),
                                        )
                                    }
                                }
                            }
                        }
                        if (refPaths.size < MAX_REFS) {
                            Box(
                                modifier = Modifier
                                    .size(84.dp)
                                    .clip(UpscalerRadii.Sharp)
                                    .background(UpscalerColors.SurfaceAlt)
                                    .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                                    .clickable(enabled = !busy, role = Role.Button, onClickLabel = "Add reference photo") { addRefPhoto() },
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = "+ REF",
                                    color = UpscalerColors.Text,
                                    fontFamily = FontFamily.Monospace,
                                    fontWeight = FontWeight.SemiBold,
                                    fontSize = 11.sp,
                                )
                            }
                        }
                    }
                    Text(
                        text = "Optional. Reference them in your prompt as @1, @2, @3, or @4.",
                        color = UpscalerColors.Weak,
                        fontSize = 12.sp,
                    )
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
                if (supportsRefs && (kind == MakeKind.PICTURE || kind == MakeKind.EDIT) && refPaths.isNotEmpty()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        refPaths.indices.forEach { idx ->
                            val refNum = idx + 1
                            Box(
                                modifier = Modifier
                                    .heightIn(min = 40.dp)
                                    .clip(UpscalerRadii.Sharp)
                                    .background(UpscalerColors.SurfaceAlt)
                                    .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                                    .clickable(enabled = !busy, role = Role.Button, onClickLabel = "Insert @$refNum") {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        promptField = insertRefChipAtCursor(promptField, refNum)
                                    }
                                    .padding(horizontal = 12.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = "[@$refNum]",
                                    color = UpscalerColors.Accent,
                                    fontFamily = FontFamily.Monospace,
                                    fontWeight = FontWeight.Bold,
                                    fontSize = 11.sp,
                                )
                            }
                        }
                    }
                }
                OutlinedTextField(
                    value = promptField,
                    onValueChange = { updated ->
                        promptField = if (updated.text.length <= MAX_PROMPT) {
                            updated
                        } else {
                            updated.copy(
                                text = updated.text.take(MAX_PROMPT),
                                selection = TextRange(
                                    updated.selection.start.coerceAtMost(MAX_PROMPT),
                                    updated.selection.end.coerceAtMost(MAX_PROMPT),
                                ),
                            )
                        }
                    },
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
            val hasSource = !kind.needsPhoto || if (remoteUrlMode) hasValidSourceUrl else photo != null
            Button(
                onClick = {
                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                    send()
                },
                enabled = !busy && promptField.text.isNotBlank() && hasSource,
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
