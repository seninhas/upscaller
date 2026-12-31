package com.upscaler.companion.ui

import android.app.Activity
import android.app.KeyguardManager
import android.content.Context
import android.content.ContextWrapper
import android.view.WindowManager
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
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
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Surface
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
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import coil.compose.AsyncImage
import coil.request.CachePolicy
import coil.request.ImageRequest
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.FilmDetail
import com.upscaler.companion.data.FilmShot
import com.upscaler.companion.data.FilmSummary
import com.upscaler.companion.data.LibraryItem
import com.upscaler.companion.data.fetchFinished
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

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

/** Hoisted to [CreateScreen] so [MaskBrushScreen] renders above the screen Scaffold cleanly. */
data class FilmTouchUpRequest(
    val filmId: String,
    val shotId: String,
    val shotIndex: Int,
    val picturePrompt: String,
    val workId: String,
    val stillPath: String,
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
 * Renders film shot cards with live `still_fit` / `clip_fit` LEDs, biometric/PIN `PRIVATE [N]`
 * unlock bar, 1-tap `APPROVE`, `RE-ROLL STILL`, `RENDER CLIP`, `REMAKE N OUT OF DATE`,
 * hoisted zero-reupload `TOUCH UP MASK`, and distinct async `BUILD DRAFT` vs `PLAY DRAFT`
 * over ExoPlayer `Range`, enforcing `FLAG_SECURE` whenever viewing Private films or shots.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun FilmDeck(
    app: UpscalerApp,
    modifier: Modifier = Modifier,
    hasBottomBar: Boolean = false,
    externalRefreshTick: Int = 0,
    onOpenMaskBrush: (FilmTouchUpRequest) -> Unit = {},
) {
    val context = LocalContext.current
    val activity = remember(context) { context.findFilmActivity() }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val haptic = LocalHapticFeedback.current
    val scope = rememberCoroutineScope()
    val config by app.vault.config.collectAsState()
    val features by app.prefs.features.collectAsState()
    val privateUnlocked by app.privateUnlocked.collectAsState()
    val supportsMask = AppPrefs.MAKE_MASK in features

    var films by remember { mutableStateOf<List<FilmSummary>?>(null) }
    var privateLockedCount by remember { mutableIntStateOf(0) }
    var selectedFilmId by rememberSaveable { mutableStateOf<String?>(null) }
    var detail by remember { mutableStateOf<FilmDetail?>(null) }
    var loading by remember { mutableStateOf(true) }
    var error by remember { mutableStateOf<String?>(null) }
    var busyAction by remember { mutableStateOf<String?>(null) }
    var buildingDraftFilmId by rememberSaveable { mutableStateOf<String?>(null) }
    var refreshTick by remember { mutableIntStateOf(0) }

    val confirmDeviceLock = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (result.resultCode == Activity.RESULT_OK) {
            app.unlockPrivateGallery()
            refreshTick++
        }
    }

    fun requestUnlockPrivate() {
        val km = context.getSystemService(Context.KEYGUARD_SERVICE) as? KeyguardManager
        if (km == null || !km.isDeviceSecure) {
            Toast.makeText(
                context,
                "Set a device screen lock (PIN, pattern, or biometric) in Settings to unlock Private films.",
                Toast.LENGTH_LONG,
            ).show()
            return
        }
        @Suppress("DEPRECATION")
        val intent = km.createConfirmDeviceCredentialIntent(
            "Unlock Private Films",
            "Confirm device lock to view private Cubiculum films",
        )
        if (intent == null) {
            Toast.makeText(
                context,
                "Device lock confirmation is unavailable on this phone.",
                Toast.LENGTH_LONG,
            ).show()
            return
        }
        confirmDeviceLock.launch(intent)
    }

    fun lockPrivateNow() {
        app.lockPrivateGallery()
        films = films?.filterNot { it.isPrivate }
        if (detail?.isPrivate == true) {
            detail = null
            selectedFilmId = films?.firstOrNull()?.id
        }
        refreshTick++
    }

    val viewingPrivate = detail?.isPrivate == true ||
        detail?.shots?.any { it.isPrivate } == true ||
        films.orEmpty().any { it.id == selectedFilmId && it.isPrivate }

    // Enforce FLAG_SECURE while supervising a Private film or shot.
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

    // Strip private films immediately when Private is locked.
    LaunchedEffect(privateUnlocked) {
        if (!privateUnlocked) {
            films = films?.filterNot { it.isPrivate }
            if (detail?.isPrivate == true) {
                detail = null
                selectedFilmId = films?.firstOrNull()?.id
            }
        }
    }

    LaunchedEffect(
        config.lanHost,
        config.tailscaleHost,
        config.port,
        config.token,
        config.spkiSha256,
        privateUnlocked,
        refreshTick,
        externalRefreshTick,
    ) {
        if (!config.isPaired) {
            loading = false
            error = "Pair with Officina PC first."
            return@LaunchedEffect
        }
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            try {
                app.router.resolve(config)
                val resp = app.api.cubiculumFilmList(app.vault.current(), includePrivate = privateUnlocked)
                films = resp.films
                privateLockedCount = resp.privateLockedCount
                if (selectedFilmId == null || resp.films.none { it.id == selectedFilmId }) {
                    selectedFilmId = resp.films.firstOrNull()?.id
                }
                error = null
            } catch (e: CancellationException) {
                throw e
            } catch (e: ApiClient.PcException) {
                error = if (e.isPrivateLocked) {
                    "Private films are locked — unlock Private above."
                } else {
                    e.message ?: "Could not load Cubiculum films"
                }
            } catch (e: Exception) {
                error = e.message ?: "Could not load Cubiculum films"
            } finally {
                loading = false
            }
        }
    }

    // Lifecycle-aware 5s shot refresh loop (2s while waiting for a newly queued draft build).
    LaunchedEffect(
        selectedFilmId,
        config.lanHost,
        config.tailscaleHost,
        config.port,
        config.token,
        config.spkiSha256,
        privateUnlocked,
        refreshTick,
        externalRefreshTick,
        buildingDraftFilmId,
    ) {
        val filmId = selectedFilmId ?: run {
            detail = null
            return@LaunchedEffect
        }
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                try {
                    val fetched = app.api.cubiculumFilm(app.vault.current(), filmId, includePrivate = privateUnlocked)
                    detail = fetched
                    error = null
                    if (buildingDraftFilmId == filmId && fetched.hasDraft) {
                        buildingDraftFilmId = null
                        Toast.makeText(context, "Draft ready to play", Toast.LENGTH_SHORT).show()
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (e: ApiClient.PcException) {
                    error = if (e.isPrivateLocked) {
                        "Private film is locked — unlock Private above."
                    } else {
                        e.message ?: "Could not load film shots"
                    }
                } catch (e: Exception) {
                    error = e.message ?: "Could not load film shots"
                }
                delay(if (buildingDraftFilmId == filmId) 2_000L else 5_000L)
            }
        }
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
        if (privateLockedCount > 0 || privateUnlocked) {
            item(key = "private-films-bar") {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (!privateUnlocked && privateLockedCount > 0) {
                        CompactActionButton(
                            label = "🔒 PRIVATE [$privateLockedCount]",
                            accent = false,
                            onClick = { requestUnlockPrivate() },
                        )
                    } else if (privateUnlocked) {
                        Row(
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            StatusTag(text = "PRIVATE UNLOCKED", color = UpscalerColors.Warn, dot = true)
                            CompactActionButton(
                                label = "LOCK",
                                accent = false,
                                onClick = { lockPrivateNow() },
                            )
                        }
                    }
                }
            }
        }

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
                        text = if (!privateUnlocked && privateLockedCount > 0) {
                            "Only private Cubiculum films are on your PC. Tap PRIVATE above to unlock them."
                        } else {
                            "No Cubiculum films on your PC yet."
                        },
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
                                .heightIn(min = 38.dp)
                                .clip(UpscalerRadii.Sharp)
                                .background(if (active) UpscalerColors.Accent else UpscalerColors.Panel)
                                .border(1.dp, if (active) UpscalerColors.Accent else UpscalerColors.Border, UpscalerRadii.Sharp)
                                .clickable {
                                    if (!active) haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    selectedFilmId = f.id
                                }
                                .padding(horizontal = 12.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = (if (f.isPrivate) "🔒 " else "") + f.name.uppercase(),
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
            val isBuildingThisDraft = buildingDraftFilmId == film.id || busyAction == "draft-${film.id}"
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
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    runAction("remake-${film.id}", "Queued outdated shots") {
                                        app.api.remakeFilmOutdated(app.vault.current(), film.id, includePrivate = privateUnlocked)
                                    }
                                },
                            )
                        }
                        if (film.hasDraft) {
                            CompactActionButton(
                                label = "PLAY DRAFT",
                                accent = film.outdatedCount == 0,
                                enabled = busyAction == null,
                                onClick = {
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    if (privateUnlocked) {
                                        app.suppressNextStopLock.set(true)
                                    }
                                    context.startActivity(
                                        PlayerActivity.intent(
                                            context = context,
                                            key = "${LibraryItem.FILM_DRAFT_KEY_PREFIX}${film.id}",
                                            name = "${film.name} (Draft)",
                                            kind = "video",
                                            includePrivate = film.isPrivate && privateUnlocked,
                                        )
                                    )
                                },
                            )
                        } else {
                            CompactActionButton(
                                label = if (isBuildingThisDraft) "BUILDING DRAFT…" else "BUILD DRAFT",
                                accent = film.outdatedCount == 0 && !isBuildingThisDraft,
                                enabled = busyAction == null && !isBuildingThisDraft,
                                onClick = {
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    busyAction = "draft-${film.id}"
                                    scope.launch {
                                        try {
                                            app.api.buildFilmDraft(app.vault.current(), film.id, includePrivate = privateUnlocked)
                                            buildingDraftFilmId = film.id
                                            Toast.makeText(context, "Draft render queued on PC", Toast.LENGTH_SHORT).show()
                                            refreshTick++
                                        } catch (e: CancellationException) {
                                            throw e
                                        } catch (e: Exception) {
                                            Toast.makeText(context, e.message ?: "Could not queue draft", Toast.LENGTH_LONG).show()
                                        } finally {
                                            busyAction = null
                                        }
                                    }
                                },
                            )
                        }
                    }
                }
            }

            items(film.shots, key = { "${film.id}-${it.id}" }) { shot ->
                val isShotPrivate = film.isPrivate || shot.isPrivate
                FilmShotCard(
                    app = app,
                    isPrivate = isShotPrivate,
                    shot = shot,
                    supportsMask = supportsMask,
                    busy = busyAction != null,
                    onApprove = {
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        runAction("approve-${shot.id}", "Shot ${shot.index + 1} approved") {
                            app.api.approveFilmShot(app.vault.current(), film.id, shot.id, includePrivate = privateUnlocked)
                        }
                    },
                    onRerollStill = {
                        runAction("reroll-${shot.id}", "Re-rolling shot ${shot.index + 1} still") {
                            app.api.rerollFilmShotStill(app.vault.current(), film.id, shot.id, includePrivate = privateUnlocked)
                        }
                    },
                    onRenderClip = {
                        runAction("clip-${shot.id}", "Rendering shot ${shot.index + 1} clip") {
                            app.api.renderFilmShotClip(app.vault.current(), film.id, shot.id, includePrivate = privateUnlocked)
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
                                        includePrivate = isShotPrivate && privateUnlocked,
                                        onProgress = { _, _ -> },
                                    )
                                    onOpenMaskBrush(
                                        FilmTouchUpRequest(
                                            filmId = film.id,
                                            shotId = shot.id,
                                            shotIndex = shot.index,
                                            picturePrompt = shot.picturePrompt,
                                            workId = workId,
                                            stillPath = stillFile.absolutePath,
                                            isPrivate = isShotPrivate,
                                        )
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

        if (!hasBottomBar) {
            item(key = "film-bottom-pad") { Box(Modifier.navigationBarsPadding()) }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun FilmShotCard(
    app: UpscalerApp,
    isPrivate: Boolean,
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
                    val thumbModel: Any = if (isPrivate) {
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
                    FlowRow(
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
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
