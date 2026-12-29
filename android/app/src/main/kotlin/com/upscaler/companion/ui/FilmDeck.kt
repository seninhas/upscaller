package com.upscaler.companion.ui

import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
import android.net.Uri
import android.view.WindowManager
import android.widget.Toast
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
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
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil.compose.AsyncImage
import coil.request.CachePolicy
import coil.request.ImageRequest
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.FilmDetail
import com.upscaler.companion.data.FilmShot
import com.upscaler.companion.data.FilmSpot
import com.upscaler.companion.data.FilmSummary
import com.upscaler.companion.data.LibraryItem
import com.upscaler.companion.data.MakeKind
import com.upscaler.companion.data.MakeRequest
import com.upscaler.companion.data.fetchFinished
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import java.io.File

internal fun filmFitColor(fit: String): Color = when (fit.trim().lowercase()) {
    "good" -> UpscalerColors.Good
    "changed", "outofdate", "out_of_date", "outdated" -> UpscalerColors.Warn
    else -> UpscalerColors.Weak
}

internal fun filmFitLabel(fit: String): String = when (fit.trim().lowercase()) {
    "good" -> "GOOD"
    "changed" -> "CHANGED"
    "outofdate", "out_of_date", "outdated" -> "OUT OF DATE"
    else -> "MISSING"
}

private data class TouchUpTarget(
    val filmId: String,
    val shot: FilmShot,
    val workId: String,
    val stillFile: File,
    val isPrivate: Boolean,
)

private tailrec fun Context.findFilmActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext.findFilmActivity()
    else -> null
}

/**
 * Cubiculum `Film` Supervision Deck (`FILMS` tab inside [CreateScreen]).
 *
 * Renders film shot cards with live `still_fit` / `clip_fit` LEDs, 1-tap `APPROVE`,
 * `RE-ROLL STILL`, `RENDER CLIP`, `REMAKE N OUT OF DATE`, zero-reupload `TOUCH UP MASK`
 * (`source_work_id` + `film_spot`), and `PLAY DRAFT` over ExoPlayer `Range`, enforcing
 * `FLAG_SECURE` whenever viewing Private films.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun FilmDeck(
    app: UpscalerApp,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val activity = remember(context) { context.findFilmActivity() }
    val scope = rememberCoroutineScope()
    val config by app.vault.config.collectAsState()
    val features by app.prefs.features.collectAsState()
    val privateUnlocked by app.privateUnlocked.collectAsState()
    val supportsMask = AppPrefs.MAKE_MASK in features

    var films by remember { mutableStateOf<List<FilmSummary>?>(null) }
    var selectedFilmId by rememberSaveable { mutableStateOf<String?>(null) }
    var detail by remember { mutableStateOf<FilmDetail?>(null) }
    var loading by remember { mutableStateOf(true) }
    var error by remember { mutableStateOf<String?>(null) }
    var busyAction by remember { mutableStateOf<String?>(null) }
    var refreshTick by remember { mutableIntStateOf(0) }

    // Touch-up mask workflow state: paint mask on shot still -> prompt dialog -> zero-upload POST /api/v1/make.
    var touchUpTarget by remember { mutableStateOf<TouchUpTarget?>(null) }
    var pendingMaskFile by remember { mutableStateOf<File?>(null) }
    var pendingMaskTarget by remember { mutableStateOf<TouchUpTarget?>(null) }
    var touchUpPrompt by remember { mutableStateOf("") }

    val viewingPrivate = detail?.isPrivate == true ||
        films.orEmpty().any { it.id == selectedFilmId && it.isPrivate }

    // Enforce FLAG_SECURE while supervising a Private film.
    DisposableEffect(activity, viewingPrivate) {
        if (activity != null && viewingPrivate) {
            val window = activity.window
            val hadSecure = (window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE) != 0
            if (!hadSecure) {
                window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
            }
            onDispose {
                if (!hadSecure) {
                    window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
                }
            }
        } else {
            onDispose {}
        }
    }

    LaunchedEffect(config, privateUnlocked, refreshTick) {
        if (!config.isPaired) {
            loading = false
            error = "Pair with Officina PC first."
            return@LaunchedEffect
        }
        try {
            val list = app.api.cubiculumFilms(config, includePrivate = privateUnlocked)
            films = list
            if (selectedFilmId == null || list.none { it.id == selectedFilmId }) {
                selectedFilmId = list.firstOrNull()?.id
            }
            error = null
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            error = e.message ?: "Could not load Cubiculum films"
        } finally {
            loading = false
        }
    }

    LaunchedEffect(selectedFilmId, config, privateUnlocked, refreshTick) {
        val filmId = selectedFilmId ?: run {
            detail = null
            return@LaunchedEffect
        }
        while (true) {
            try {
                detail = app.api.cubiculumFilm(config, filmId, includePrivate = privateUnlocked)
                error = null
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                error = e.message ?: "Could not load film shots"
            }
            delay(5_000L)
        }
    }

    // Full-screen mask brush when touching up a shot still.
    val activeTouchUp = touchUpTarget
    if (activeTouchUp != null) {
        MaskBrushScreen(
            photoUri = Uri.fromFile(activeTouchUp.stillFile),
            app = app,
            sourceWorkId = activeTouchUp.workId,
            online = true,
            onDismiss = { touchUpTarget = null },
            onApply = { maskFile, _ ->
                touchUpTarget = null
                pendingMaskTarget = activeTouchUp
                pendingMaskFile = maskFile
                touchUpPrompt = activeTouchUp.shot.picturePrompt
            },
        )
        return
    }

    // Touch-up prompt confirmation dialog -> queues zero-photo-upload POST /api/v1/make with source_work_id + film_spot.
    val maskTarget = pendingMaskTarget
    val maskFile = pendingMaskFile
    if (maskTarget != null && maskFile != null) {
        AlertDialog(
            onDismissRequest = {
                runCatching { maskFile.delete() }
                pendingMaskFile = null
                pendingMaskTarget = null
            },
            containerColor = UpscalerColors.Panel,
            titleContentColor = UpscalerColors.Text,
            textContentColor = UpscalerColors.Weak,
            title = {
                Text(
                    text = "TOUCH UP SHOT ${maskTarget.shot.index + 1}",
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    fontSize = 14.sp,
                )
            },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        text = "Mask will be sent directly against work ${maskTarget.workId} on PC (zero photo re-upload).",
                        color = UpscalerColors.Weak,
                        fontSize = 12.sp,
                    )
                    OutlinedTextField(
                        value = touchUpPrompt,
                        onValueChange = { touchUpPrompt = it.take(4000) },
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
                    enabled = touchUpPrompt.isNotBlank(),
                    onClick = {
                        val promptText = touchUpPrompt.trim()
                        val target = maskTarget
                        val stagedMask = maskFile
                        pendingMaskFile = null
                        pendingMaskTarget = null
                        scope.launch {
                            try {
                                val req = MakeRequest(
                                    prompt = promptText,
                                    kind = MakeKind.EDIT,
                                    photo = false,
                                    mask = true,
                                    sourceWorkId = target.workId,
                                    filmSpot = FilmSpot(filmId = target.filmId, shotId = target.shot.id),
                                )
                                app.queueMake(
                                    request = req,
                                    staged = null,
                                    maskFile = stagedMask,
                                )
                                Toast.makeText(context, "Mask touch-up queued on PC", Toast.LENGTH_SHORT).show()
                                refreshTick++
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
                        runCatching { maskFile.delete() }
                        pendingMaskFile = null
                        pendingMaskTarget = null
                    },
                ) {
                    Text("CANCEL", color = UpscalerColors.Text, fontFamily = FontFamily.Monospace)
                }
            },
        )
    }

    fun runAction(tag: String, toastDone: String, block: suspend () -> Unit) {
        if (busyAction != null) return
        busyAction = tag
        scope.launch {
            try {
                block()
                Toast.makeText(context, toastDone, Toast.LENGTH_SHORT).show()
                refreshTick++
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Toast.makeText(context, e.message ?: "Action failed", Toast.LENGTH_LONG).show()
            } finally {
                busyAction = null
            }
        }
    }

    LazyColumn(
        modifier = modifier.fillMaxSize(),
        contentPadding = PaddingValues(12.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        if (loading) {
            item(key = "loading") {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(24.dp),
                    horizontalArrangement = Arrangement.Center,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    CircularProgressIndicator(Modifier.size(18.dp), color = UpscalerColors.Accent, strokeWidth = 2.dp)
                }
            }
        }

        error?.let { msg ->
            item(key = "error") {
                UpscalerCard {
                    Text(msg, color = UpscalerColors.Bad, fontSize = 12.sp)
                    CompactActionButton(label = "RETRY", accent = true, onClick = { refreshTick++ })
                }
            }
        }

        val filmList = films.orEmpty()
        if (!loading && filmList.isEmpty() && error == null) {
            item(key = "empty") {
                UpscalerCard {
                    Text(
                        text = "No Cubiculum films on your PC yet.",
                        color = UpscalerColors.Weak,
                        fontSize = 13.sp,
                    )
                }
            }
        }

        if (filmList.size > 1) {
            item(key = "film-selector") {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    filmList.forEach { f ->
                        val active = f.id == selectedFilmId
                        Box(
                            modifier = Modifier
                                .height(30.dp)
                                .clip(UpscalerRadii.Sharp)
                                .background(if (active) UpscalerColors.Accent else UpscalerColors.Panel)
                                .border(1.dp, if (active) UpscalerColors.Accent else UpscalerColors.Border, UpscalerRadii.Sharp)
                                .clickable { selectedFilmId = f.id }
                                .padding(horizontal = 10.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = f.name.uppercase(),
                                color = if (active) UpscalerColors.OnAccent else UpscalerColors.Text,
                                fontFamily = FontFamily.Monospace,
                                fontWeight = if (active) FontWeight.Bold else FontWeight.Medium,
                                fontSize = 10.sp,
                                maxLines = 1,
                            )
                        }
                    }
                }
            }
        }

        detail?.let { film ->
            item(key = "film-header-${film.id}") {
                UpscalerCard {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Text(
                                text = film.name,
                                color = UpscalerColors.Text,
                                fontWeight = FontWeight.Bold,
                                fontSize = 15.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            Text(
                                text = "${film.shots.size} SHOTS" + if (film.shape.isNotBlank()) " · ${film.shape.uppercase()}" else "",
                                color = UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 10.sp,
                            )
                        }
                        if (film.isPrivate) {
                            StatusTag(text = "PRIVATE", color = UpscalerColors.Warn, dot = true)
                        }
                    }
                    if (film.style.isNotBlank()) {
                        Text(
                            text = film.style,
                            color = UpscalerColors.Weak,
                            fontSize = 12.sp,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    FlowRow(
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        if (film.outdatedCount > 0) {
                            CompactActionButton(
                                label = "REMAKE ${film.outdatedCount} OUT OF DATE",
                                accent = true,
                                enabled = busyAction == null,
                                onClick = {
                                    runAction("remake-${film.id}", "Queued outdated shots") {
                                        app.api.remakeFilmOutdated(config, film.id, includePrivate = privateUnlocked)
                                    }
                                },
                            )
                        }
                        CompactActionButton(
                            label = if (busyAction == "draft-${film.id}") "BUILDING…" else "PLAY DRAFT",
                            accent = film.outdatedCount == 0,
                            enabled = busyAction == null,
                            onClick = {
                                busyAction = "draft-${film.id}"
                                scope.launch {
                                    try {
                                        if (!film.hasDraft) {
                                            app.api.buildFilmDraft(config, film.id, includePrivate = privateUnlocked)
                                        }
                                        if (privateUnlocked) {
                                            app.suppressNextStopLock.set(true)
                                        }
                                        context.startActivity(
                                            PlayerActivity.intent(
                                                context = context,
                                                key = "${LibraryItem.FILM_DRAFT_KEY_PREFIX}${film.id}",
                                                name = "${film.name} (Draft)",
                                                kind = "video",
                                                includePrivate = film.isPrivate,
                                            )
                                        )
                                    } catch (e: CancellationException) {
                                        throw e
                                    } catch (e: Exception) {
                                        Toast.makeText(context, e.message ?: "Draft unavailable", Toast.LENGTH_LONG).show()
                                    } finally {
                                        busyAction = null
                                    }
                                }
                            },
                        )
                    }
                }
            }

            items(film.shots, key = { "${film.id}-${it.id}" }) { shot ->
                FilmShotCard(
                    app = app,
                    film = film,
                    shot = shot,
                    supportsMask = supportsMask,
                    busy = busyAction != null,
                    onApprove = {
                        runAction("approve-${shot.id}", "Shot ${shot.index + 1} approved") {
                            app.api.approveFilmShot(config, film.id, shot.id, includePrivate = privateUnlocked)
                        }
                    },
                    onRerollStill = {
                        runAction("reroll-${shot.id}", "Re-rolling shot ${shot.index + 1} still") {
                            app.api.rerollFilmShotStill(config, film.id, shot.id, includePrivate = privateUnlocked)
                        }
                    },
                    onRenderClip = {
                        runAction("clip-${shot.id}", "Rendering shot ${shot.index + 1} clip") {
                            app.api.renderFilmShotClip(config, film.id, shot.id, includePrivate = privateUnlocked)
                        }
                    },
                    onTouchUpMask = shot.stillWorkId?.takeIf { supportsMask }?.let { workId ->
                        {
                            busyAction = "mask-${shot.id}"
                            scope.launch {
                                try {
                                    val stillFile = fetchFinished(
                                        app = app,
                                        key = "${LibraryItem.CUBICULUM_KEY_PREFIX}$workId",
                                        name = "shot_${shot.index + 1}.png",
                                        includePrivate = film.isPrivate && privateUnlocked,
                                        onProgress = { _, _ -> },
                                    )
                                    touchUpTarget = TouchUpTarget(
                                        filmId = film.id,
                                        shot = shot,
                                        workId = workId,
                                        stillFile = stillFile,
                                        isPrivate = film.isPrivate,
                                    )
                                } catch (e: CancellationException) {
                                    throw e
                                } catch (e: Exception) {
                                    Toast.makeText(context, e.message ?: "Could not load shot still", Toast.LENGTH_LONG).show()
                                } finally {
                                    busyAction = null
                                }
                            }
                        }
                    },
                )
            }
        }

        item(key = "film-bottom-pad") { Box(Modifier.navigationBarsPadding()) }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun FilmShotCard(
    app: UpscalerApp,
    film: FilmDetail,
    shot: FilmShot,
    supportsMask: Boolean,
    busy: Boolean,
    onApprove: () -> Unit,
    onRerollStill: () -> Unit,
    onRenderClip: () -> Unit,
    onTouchUpMask: (() -> Unit)?,
) {
    val context = LocalContext.current
    val cfg = app.vault.current()

    Surface(
        shape = UpscalerRadii.Sharp,
        color = UpscalerColors.Panel,
        border = BorderStroke(1.dp, UpscalerColors.Border),
    ) {
        Column(
            modifier = Modifier.fillMaxWidth().padding(10.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp),
                verticalAlignment = Alignment.Top,
            ) {
                if (shot.stillWorkId != null) {
                    val key = "${LibraryItem.CUBICULUM_KEY_PREFIX}${shot.stillWorkId}"
                    val thumbModel: Any = if (film.isPrivate) {
                        ImageRequest.Builder(context)
                            .data(app.api.libraryThumbUrl(cfg, key))
                            .diskCachePolicy(CachePolicy.DISABLED)
                            .memoryCacheKey("cub:private:$key")
                            .build()
                    } else {
                        app.api.libraryThumbUrl(cfg, key)
                    }
                    AsyncImage(
                        model = thumbModel,
                        contentDescription = "Shot ${shot.index + 1} still",
                        contentScale = ContentScale.Crop,
                        modifier = Modifier
                            .size(width = 84.dp, height = 54.dp)
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(1.dp, UpscalerColors.Divider, UpscalerRadii.Sharp),
                    )
                }
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = "SHOT %02d".format(shot.index + 1),
                            color = UpscalerColors.Text,
                            fontFamily = FontFamily.Monospace,
                            fontWeight = FontWeight.Bold,
                            fontSize = 11.sp,
                        )
                        StatusTag(
                            text = "STILL ${filmFitLabel(shot.stillFit)}",
                            color = filmFitColor(shot.stillFit),
                            dot = true,
                        )
                        StatusTag(
                            text = "CLIP ${filmFitLabel(shot.clipFit)}",
                            color = filmFitColor(shot.clipFit),
                            dot = true,
                        )
                    }
                    val desc = shot.picturePrompt.ifBlank { shot.motionPrompt }
                    if (desc.isNotBlank()) {
                        Text(
                            text = desc,
                            color = UpscalerColors.Weak,
                            fontSize = 12.sp,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
            }

            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                CompactActionButton(
                    label = if (shot.approved) "APPROVED" else "APPROVE",
                    accent = !shot.approved && shot.stillWorkId != null,
                    enabled = !busy && !shot.approved && shot.stillWorkId != null,
                    onClick = onApprove,
                )
                CompactActionButton(
                    label = "RE-ROLL STILL",
                    accent = false,
                    enabled = !busy,
                    onClick = onRerollStill,
                )
                CompactActionButton(
                    label = "RENDER CLIP",
                    accent = false,
                    enabled = !busy && (shot.stillWorkId != null || shot.start.equals("own", ignoreCase = true)),
                    onClick = onRenderClip,
                )
                if (supportsMask && onTouchUpMask != null) {
                    CompactActionButton(
                        label = "TOUCH UP MASK",
                        accent = false,
                        enabled = !busy,
                        onClick = onTouchUpMask,
                    )
                }
            }
        }
    }
}
