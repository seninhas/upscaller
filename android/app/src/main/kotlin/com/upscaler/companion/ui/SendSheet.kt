package com.upscaler.companion.ui

import android.content.Intent
import android.media.MediaMetadataRetriever
import android.net.Uri
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.RangeSlider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.DuplicateUrlGuard
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.LinkRules
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * The "send to PC" bottom sheet behind the share sheet and Quick Settings tile.
 *
 * @param linkField replaces the read-only link preview, for a caller whose link can be edited
 * @param openApp set when nothing can be sent until the phone is paired: replaces sending
 */
@Composable
fun SendSheet(
    app: UpscalerApp,
    urls: List<String>,
    uris: List<Uri>,
    onClose: () -> Unit,
    linkField: (@Composable () -> Unit)? = null,
    openApp: (() -> Unit)? = null,
) {
    val context = LocalContext.current
    val haptic = LocalHapticFeedback.current
    val scope = rememberCoroutineScope()
    val cfg by app.vault.config.collectAsState()
    var mode by rememberSaveable { mutableStateOf(cfg.defaultMode) }
    var pcOnline by remember { mutableStateOf<Boolean?>(null) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    val features by app.prefs.features.collectAsState()
    val savedPresetId by app.prefs.selectedPresetId.collectAsState()
    var selectedPresetId by rememberSaveable { mutableStateOf(savedPresetId) }
    var choosing by rememberSaveable { mutableStateOf<String?>(null) }
    var pictures by rememberSaveable { mutableStateOf(false) }
    var duplicateUrls by remember { mutableStateOf<Set<String>>(emptySet()) }

    // Inline [IN / OUT] video trim state for single local video/* > 3s.
    var videoDurationMs by remember(uris) { mutableLongStateOf(0L) }
    var trimStartMs by remember(uris) { mutableLongStateOf(0L) }
    var trimEndMs by remember(uris) { mutableLongStateOf(0L) }

    val mediaFilter = remember(uris) {
        if (uris.isEmpty()) {
            null
        } else {
            val mimes = uris.mapNotNull { context.contentResolver.getType(it)?.lowercase() }
            when {
                mimes.isNotEmpty() && mimes.all { it.startsWith("video/") } -> "video"
                mimes.isNotEmpty() && mimes.all { it.startsWith("image/") } -> "picture"
                else -> null
            }
        }
    }
    val collection = urls.singleOrNull()?.takeIf { openApp == null && uris.isEmpty() && pcOnline == true && canChoose(urls, features) }

    BackHandler(enabled = busy) {}

    LaunchedEffect(cfg.lanHost, cfg.tailscaleHost, cfg.port, cfg.token, cfg.spkiSha256) {
        pcOnline = if (cfg.isPaired) {
            app.router.resolve(cfg) != null || app.api.ping(cfg)
        } else {
            false
        }
    }

    // Duplicate URL guard: check PendingIngestDao + live PC queue URLs.
    LaunchedEffect(urls, pcOnline, cfg) {
        if (urls.isEmpty()) {
            duplicateUrls = emptySet()
            return@LaunchedEffect
        }
        val pendingUrls = runCatching {
            app.db.dao().getAll().mapNotNull { it.url }
        }.getOrDefault(emptyList())
        val pcUrls = if (pcOnline == true && cfg.isPaired) {
            runCatching { app.api.items(cfg).mapNotNull { it.link } }.getOrDefault(emptyList())
        } else {
            emptyList()
        }
        duplicateUrls = DuplicateUrlGuard.findDuplicates(urls, pendingUrls, pcUrls)
    }

    // Probe local video duration for contextual [IN / OUT] trim slider.
    LaunchedEffect(uris) {
        videoDurationMs = 0L
        trimStartMs = 0L
        trimEndMs = 0L
        val singleUri = uris.singleOrNull() ?: return@LaunchedEffect
        val mime = context.contentResolver.getType(singleUri)?.lowercase().orEmpty()
        if (!mime.startsWith("video/")) return@LaunchedEffect
        val dur = withContext(Dispatchers.IO) {
            runCatching {
                val retriever = MediaMetadataRetriever()
                try {
                    retriever.setDataSource(context, singleUri)
                    retriever.extractMetadata(MediaMetadataRetriever.METADATA_KEY_DURATION)?.toLongOrNull() ?: 0L
                } finally {
                    runCatching { retriever.release() }
                }
            }.getOrDefault(0L)
        }
        if (dur > 3_000L) {
            videoDurationMs = dur
            trimStartMs = 0L
            trimEndMs = dur
        }
    }

    val showTrimControl = videoDurationMs > 3_000L && (AppPrefs.TRIM in features || pcOnline == false)

    choosing?.let { PlaylistDialog(app, it, mode, onClose = { choosing = null }, onDone = onClose, pictures = pictures) }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .clickable(enabled = !busy) { onClose() },
        contentAlignment = Alignment.BottomCenter,
    ) {
        Surface(
            modifier = Modifier
                .fillMaxWidth()
                .clickable(enabled = false) {},
            shape = UpscalerRadii.SheetTop,
            color = UpscalerColors.Panel,
            border = BorderStroke(1.dp, UpscalerColors.Border),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .navigationBarsPadding()
                    .imePadding()
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 16.dp, vertical = 10.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                // Drag handle
                Box(
                    modifier = Modifier
                        .align(Alignment.CenterHorizontally)
                        .width(36.dp)
                        .height(3.dp)
                        .clip(RoundedCornerShape(2.dp))
                        .background(UpscalerColors.Border)
                )

                // Header
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        BrandMark()
                        Column {
                            Text(
                                text = "SEND TO PC",
                                color = UpscalerColors.Text,
                                fontWeight = FontWeight.Bold,
                                fontSize = 14.sp,
                                letterSpacing = 0.8.sp,
                            )
                            Text(
                                text = if (cfg.isPaired) cfg.pcName.uppercase() else "UNPAIRED",
                                color = UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 10.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                    val (badgeText, badgeColor) = when {
                        !cfg.isPaired -> "UNPAIRED" to UpscalerColors.Warn
                        pcOnline == true -> "WI-FI" to UpscalerColors.Good
                        pcOnline == false -> "OFFLINE" to UpscalerColors.Warn
                        else -> "PROBE…" to UpscalerColors.Weak
                    }
                    StatusTag(text = badgeText, color = badgeColor, dot = true)
                }

                // Target preview boxes
                if (linkField != null) {
                    linkField()
                } else if (urls.isNotEmpty()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .padding(10.dp),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Box(
                            modifier = Modifier
                                .size(32.dp)
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.AccentSoft),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                painter = painterResource(R.drawable.ic_link),
                                contentDescription = null,
                                tint = UpscalerColors.Accent,
                                modifier = Modifier.size(18.dp),
                            )
                        }
                        Column(
                            modifier = Modifier.weight(1f),
                            verticalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            SectionHeader(
                                if (urls.size == 1) "URL TARGET" else "${urls.size} URL TARGETS"
                            )
                            Text(
                                text = urls.first(),
                                color = UpscalerColors.Text,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 12.sp,
                                maxLines = 2,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                }

                if (uris.isNotEmpty()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .padding(10.dp),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Box(
                            modifier = Modifier
                                .size(32.dp)
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.AccentSoft),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                painter = painterResource(R.drawable.ic_photo_library),
                                contentDescription = null,
                                tint = UpscalerColors.Accent,
                                modifier = Modifier.size(18.dp),
                            )
                        }
                        Column(
                            modifier = Modifier.weight(1f),
                            verticalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            Text(
                                text = if (uris.size == 1) "1 MEDIA FILE" else "${uris.size} MEDIA FILES",
                                color = UpscalerColors.Text,
                                fontFamily = FontFamily.Monospace,
                                fontWeight = FontWeight.SemiBold,
                                fontSize = 12.sp,
                            )
                            Text(
                                text = if (pcOnline == true) "LAN STREAM · ORIGINAL" else "STAGE OFFLINE · AUTO-SYNC",
                                color = UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 10.sp,
                            )
                        }
                    }
                }

                if (duplicateUrls.isNotEmpty()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Warn.copy(alpha = 0.14f))
                            .border(1.dp, UpscalerColors.Warn.copy(alpha = 0.65f), UpscalerRadii.Sharp)
                            .padding(horizontal = 10.dp, vertical = 7.dp),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = if (duplicateUrls.size == 1) "ALREADY QUEUED" else "ALREADY QUEUED (${duplicateUrls.size})",
                            color = UpscalerColors.Warn,
                            fontFamily = FontFamily.Monospace,
                            fontWeight = FontWeight.Bold,
                            fontSize = 10.sp,
                            letterSpacing = 0.5.sp,
                            modifier = Modifier.weight(1f),
                        )
                        CompactActionButton(
                            label = "VIEW ON DECK",
                            accent = false,
                            onClick = {
                                context.startActivity(
                                    MainActivity.intent(context, Route.Deck).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                                )
                                onClose()
                            },
                        )
                    }
                }

                if (showTrimControl) {
                    val isTrimmed = trimStartMs > 0L || trimEndMs < videoDurationMs - 250L
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .padding(horizontal = 10.dp, vertical = 8.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text(
                                text = "TRIM [IN / OUT] · ${Formatters.duration(trimStartMs / 1000L)}–${Formatters.duration(trimEndMs / 1000L)}",
                                color = if (isTrimmed) UpscalerColors.Accent else UpscalerColors.Text,
                                fontFamily = FontFamily.Monospace,
                                fontWeight = FontWeight.SemiBold,
                                fontSize = 10.sp,
                                letterSpacing = 0.4.sp,
                            )
                            if (isTrimmed) {
                                CompactActionButton(
                                    label = "RESET",
                                    accent = false,
                                    enabled = !busy,
                                    onClick = {
                                        trimStartMs = 0L
                                        trimEndMs = videoDurationMs
                                    },
                                )
                            }
                        }
                        RangeSlider(
                            value = trimStartMs.toFloat()..trimEndMs.toFloat(),
                            onValueChange = { range ->
                                val minSpan = 500f
                                val s = range.start.coerceIn(0f, (videoDurationMs - minSpan).coerceAtLeast(0f))
                                val e = range.endInclusive.coerceIn(s + minSpan, videoDurationMs.toFloat())
                                trimStartMs = s.toLong()
                                trimEndMs = e.toLong()
                            },
                            valueRange = 0f..videoDurationMs.toFloat(),
                            enabled = !busy,
                            colors = SliderDefaults.colors(
                                thumbColor = UpscalerColors.Accent,
                                activeTrackColor = UpscalerColors.Accent,
                                inactiveTrackColor = UpscalerColors.Border,
                            ),
                            modifier = Modifier.fillMaxWidth().height(44.dp),
                        )
                    }
                }

                if (collection != null && LinkRules.namesOneVideo(collection)) {
                    CompactActionButton(label = "CHOOSE FROM THE PLAYLIST", accent = false, enabled = !busy) {
                        pictures = false
                        choosing = collection
                    }
                }

                // Mode selector
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    SectionHeader("PIPELINE MODE")
                    SegmentedModeBar(
                        selected = mode,
                        onSelect = { mode = it },
                        modifier = Modifier.fillMaxWidth(),
                    )
                    WishBar(app, mode)
                    PresetChipBar(
                        app = app,
                        mode = mode,
                        mediaFilter = mediaFilter,
                        selectedPresetId = selectedPresetId,
                        onSelect = { id ->
                            selectedPresetId = id
                            app.prefs.setSelectedPresetId(id)
                        },
                    )
                }

                error?.let {
                    Text(
                        text = it,
                        color = UpscalerColors.Bad,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                    )
                }

                // Footer buttons
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    OutlinedButton(
                        modifier = Modifier.weight(1f).height(42.dp),
                        shape = UpscalerRadii.Sharp,
                        border = BorderStroke(1.dp, UpscalerColors.Border),
                        colors = ButtonDefaults.outlinedButtonColors(
                            containerColor = UpscalerColors.SurfaceAlt,
                            contentColor = UpscalerColors.Text,
                        ),
                        enabled = !busy,
                        onClick = { onClose() },
                    ) {
                        Text(
                            text = "CANCEL",
                            fontFamily = FontFamily.Monospace,
                            fontSize = 12.sp,
                            fontWeight = FontWeight.SemiBold,
                        )
                    }
                    Button(
                        modifier = Modifier.weight(2f).height(42.dp),
                        shape = UpscalerRadii.Sharp,
                        colors = ButtonDefaults.buttonColors(
                            containerColor = UpscalerColors.Accent,
                            contentColor = UpscalerColors.OnAccent,
                        ),
                        enabled = !busy && (openApp != null || urls.isNotEmpty() || uris.isNotEmpty()),
                        onClick = onClick@{
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            if (openApp != null) {
                                openApp()
                                return@onClick
                            }
                            if (collection != null && !LinkRules.namesOneVideo(collection)) {
                                pictures = false
                                choosing = collection
                                return@onClick
                            }
                            busy = true
                            error = null
                            scope.launch {
                                try {
                                    if (pcOnline == true && uris.isEmpty() && app.isGallery(urls)) {
                                        pictures = true
                                        choosing = urls.first()
                                        busy = false
                                        return@launch
                                    }
                                    app.vault.updateDefaultMode(mode)
                                    val activePreset = selectedPresetId?.takeIf { mode != com.upscaler.companion.data.IngestMode.DOWNLOAD_ONLY }
                                    val effectiveTrimStart = if (showTrimControl && (trimStartMs > 0L || trimEndMs < videoDurationMs - 250L)) trimStartMs else null
                                    val effectiveTrimEnd = if (showTrimControl && (trimStartMs > 0L || trimEndMs < videoDurationMs - 250L)) trimEndMs else null
                                    app.queueLinks(urls, mode, presetId = activePreset)
                                    val stagedCount = app.stageMedia(
                                        uris = uris,
                                        mode = mode,
                                        presetId = activePreset,
                                        trimStartMs = effectiveTrimStart,
                                        trimEndMs = effectiveTrimEnd,
                                    )
                                    val total = urls.size + stagedCount
                                    val msg = if (pcOnline == true) {
                                        "Sent $total item(s) to ${cfg.pcName}"
                                    } else {
                                        "Staged $total item(s) for Wi-Fi sync"
                                    }
                                    Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
                                    onClose()
                                } catch (e: CancellationException) {
                                    throw e
                                } catch (e: Exception) {
                                    busy = false
                                    error = e.message ?: "Failed to queue items"
                                }
                            }
                        },
                    ) {
                        if (busy) {
                            CircularProgressIndicator(
                                strokeWidth = 2.dp,
                                color = UpscalerColors.OnAccent,
                                modifier = Modifier.size(16.dp),
                            )
                        } else {
                            Text(
                                text = when {
                                    openApp != null -> "OPEN APP TO PAIR"
                                    collection != null && !LinkRules.namesOneVideo(collection) -> "CHOOSE VIDEOS"
                                    collection != null -> "JUST THIS VIDEO"
                                    pcOnline == true -> "SEND NOW"
                                    else -> "STAGE OFFLINE"
                                },
                                fontFamily = FontFamily.Monospace,
                                fontSize = 12.sp,
                                fontWeight = FontWeight.Bold,
                            )
                        }
                    }
                }
                Spacer(Modifier.height(2.dp))
            }
        }
    }
}
