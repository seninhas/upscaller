package com.upscaler.companion.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.LinkInfo

@Composable
internal fun QuickIngestCommandStrip(
    app: UpscalerApp,
    expanded: Boolean,
    onToggleExpanded: () -> Unit,
    urlInput: String,
    onUrlChange: (String) -> Unit,
    mode: IngestMode,
    onModeSelect: (IngestMode) -> Unit,
    selectedPresetId: String?,
    onSelectPreset: (String?) -> Unit,
    online: Boolean,
    busy: Boolean,
    inspecting: Boolean,
    inspected: LinkInfo?,
    error: String?,
    onDismissInfo: () -> Unit,
    onDismissError: () -> Unit,
    onPaste: () -> Unit,
    onPickMedia: () -> Unit,
    onScan: (() -> Unit)?,
    onInspect: () -> Unit,
    onSend: () -> Unit,
    onChoosePlaylist: (() -> Unit)?,
) {
    var inputFocused by remember { mutableStateOf(false) }
    val haptic = LocalHapticFeedback.current

    Surface(color = UpscalerColors.Panel) {
        Column(modifier = Modifier.fillMaxWidth()) {
            // Collapsible header bar (+ SEND LINK / MEDIA ▾) for vertical queue breathing room
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = 40.dp)
                    .clickable {
                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        onToggleExpanded()
                    }
                    .padding(horizontal = 12.dp, vertical = 6.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Row(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(
                        text = "+ SEND LINK / MEDIA",
                        color = if (expanded) UpscalerColors.Text else UpscalerColors.Weak,
                        fontFamily = FontFamily.Monospace,
                        fontWeight = FontWeight.Bold,
                        fontSize = 11.sp,
                        letterSpacing = 0.6.sp,
                    )
                    if (!expanded) {
                        StatusTag(text = modeShortLabel(mode), color = UpscalerColors.Accent)
                    }
                }
                Icon(
                    painter = painterResource(if (expanded) R.drawable.ic_expand_less else R.drawable.ic_expand_more),
                    contentDescription = if (expanded) "Collapse quick ingest" else "Expand quick ingest",
                    tint = UpscalerColors.Weak,
                    modifier = Modifier.size(18.dp),
                )
            }

            AnimatedVisibility(visible = expanded) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(start = 12.dp, end = 12.dp, bottom = 10.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    // Row 1: URL input + PASTE + +MEDIA
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Row(
                            modifier = Modifier
                                .weight(1f)
                                .height(40.dp)
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.Bg)
                                .border(
                                    width = 1.dp,
                                    color = if (inputFocused) UpscalerColors.Accent else UpscalerColors.Border,
                                    shape = UpscalerRadii.Sharp,
                                )
                                .padding(start = 9.dp, end = if (urlInput.isNotEmpty()) 0.dp else 9.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Box(
                                modifier = Modifier.weight(1f),
                                contentAlignment = Alignment.CenterStart,
                            ) {
                                if (urlInput.isEmpty()) {
                                    Text(
                                        text = "Paste URL or share link…",
                                        color = UpscalerColors.Weak,
                                        fontFamily = FontFamily.Monospace,
                                        fontSize = 12.sp,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                BasicTextField(
                                    value = urlInput,
                                    onValueChange = onUrlChange,
                                    singleLine = true,
                                    cursorBrush = SolidColor(UpscalerColors.Accent),
                                    textStyle = TextStyle(
                                        color = UpscalerColors.Text,
                                        fontFamily = FontFamily.Monospace,
                                        fontSize = 12.sp,
                                    ),
                                    keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                                    keyboardActions = KeyboardActions(onSend = {
                                        haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        onSend()
                                    }),
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .onFocusChanged { inputFocused = it.isFocused },
                                )
                            }
                            if (urlInput.isNotEmpty()) {
                                Box(
                                    modifier = Modifier
                                        .size(40.dp)
                                        .clip(UpscalerRadii.Sharp)
                                        .clickable { onUrlChange("") },
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Icon(
                                        imageVector = Icons.Default.Close,
                                        contentDescription = "Clear URL",
                                        tint = UpscalerColors.Weak,
                                        modifier = Modifier.size(16.dp),
                                    )
                                }
                            }
                        }

                        CommandStripButton(
                            label = "PASTE",
                            enabled = !busy,
                            onClick = onPaste,
                        )
                        CommandStripButton(
                            label = "+MEDIA",
                            enabled = !busy,
                            onClick = onPickMedia,
                        )
                    }

                    // Optional compact Link Info strip
                    if (inspecting) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.Bg)
                                .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                                .padding(horizontal = 9.dp, vertical = 8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            CircularProgressIndicator(
                                strokeWidth = 1.5.dp,
                                color = UpscalerColors.Accent,
                                modifier = Modifier.size(12.dp),
                            )
                            Text(
                                text = "PROBING LINK…",
                                color = UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 11.sp,
                            )
                        }
                    } else if (inspected != null) {
                        val telemetry = buildList {
                            if (inspected.site.isNotBlank()) add(inspected.site)
                            inspected.height?.let { add("${it}p") }
                            inspected.fps?.let { add("${it.toInt()}fps") }
                            inspected.seconds?.let { add(Formatters.duration(it.toLong())) }
                            inspected.sizeBytes?.let { add(Formatters.bytes(it)) }
                        }.joinToString(" · ")
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.Bg)
                                .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                                .padding(start = 9.dp, top = 4.dp, bottom = 4.dp, end = 2.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            Column(
                                modifier = Modifier.weight(1f),
                                verticalArrangement = Arrangement.spacedBy(2.dp),
                            ) {
                                if (telemetry.isNotBlank()) {
                                    Text(
                                        text = telemetry,
                                        color = UpscalerColors.Good,
                                        fontFamily = FontFamily.Monospace,
                                        fontSize = 10.sp,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                if (inspected.title.isNotBlank()) {
                                    Text(
                                        text = inspected.title,
                                        color = UpscalerColors.Text,
                                        fontSize = 12.sp,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                            }
                            Box(
                                modifier = Modifier
                                    .size(40.dp)
                                    .clip(UpscalerRadii.Sharp)
                                    .clickable(onClick = onDismissInfo),
                                contentAlignment = Alignment.Center,
                            ) {
                                Icon(
                                    imageVector = Icons.Default.Close,
                                    contentDescription = "Dismiss link info",
                                    tint = UpscalerColors.Weak,
                                    modifier = Modifier.size(16.dp),
                                )
                            }
                        }
                    }

                    if (error != null) {
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.Bg)
                                .border(1.dp, UpscalerColors.Bad.copy(alpha = 0.65f), UpscalerRadii.Sharp)
                                .padding(start = 9.dp, end = 2.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            Text(
                                text = error,
                                color = UpscalerColors.Bad,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 10.sp,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                                modifier = Modifier.weight(1f),
                            )
                            Box(
                                modifier = Modifier
                                    .size(40.dp)
                                    .clip(UpscalerRadii.Sharp)
                                    .clickable(onClick = onDismissError),
                                contentAlignment = Alignment.Center,
                            ) {
                                Icon(
                                    imageVector = Icons.Default.Close,
                                    contentDescription = "Dismiss error",
                                    tint = UpscalerColors.Bad,
                                    modifier = Modifier.size(16.dp),
                                )
                            }
                        }
                    }

                    if (onChoosePlaylist != null) {
                        CompactActionButton(
                            label = "CHOOSE FROM THE PLAYLIST",
                            accent = false,
                            enabled = !busy,
                            onClick = onChoosePlaylist,
                        )
                    }

                    // Row 2: SegmentedModeBar + optional INFO + Signal Red SEND
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        SegmentedModeBar(
                            selected = mode,
                            onSelect = onModeSelect,
                            modifier = Modifier.weight(1f),
                        )
                        if (urlInput.isNotBlank()) {
                            CommandStripButton(
                                label = "INFO",
                                enabled = online && !inspecting && !busy,
                                onClick = onInspect,
                            )
                        }
                        val sendEnabled = urlInput.isNotBlank() && !busy
                        Box(
                            modifier = Modifier
                                .height(40.dp)
                                .clip(UpscalerRadii.Sharp)
                                .background(if (sendEnabled) UpscalerColors.Accent else UpscalerColors.AccentSoft)
                                .border(
                                    1.dp,
                                    if (sendEnabled) UpscalerColors.Accent else UpscalerColors.Border,
                                    UpscalerRadii.Sharp,
                                )
                                .clickable(enabled = sendEnabled) {
                                    haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                    onSend()
                                }
                                .padding(horizontal = 14.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = "SEND",
                                color = if (sendEnabled) UpscalerColors.OnAccent else UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.Bold,
                                letterSpacing = 0.5.sp,
                            )
                        }
                    }
                    if (onScan != null) {
                        CompactActionButton(label = "SCAN AN OLD PHOTO", accent = false, enabled = !busy, onClick = onScan)
                    }
                    WishBar(app, mode)
                    PresetChipBar(
                        app = app,
                        mode = mode,
                        mediaFilter = null,
                        selectedPresetId = selectedPresetId,
                        onSelect = onSelectPreset,
                    )
                }
            }
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
        }
    }
}

@Composable
private fun CommandStripButton(
    label: String,
    enabled: Boolean,
    onClick: () -> Unit,
) {
    Box(
        modifier = Modifier
            .height(40.dp)
            .clip(UpscalerRadii.Sharp)
            .background(UpscalerColors.SurfaceAlt)
            .border(
                1.dp,
                if (enabled) UpscalerColors.Border else UpscalerColors.Divider,
                UpscalerRadii.Sharp,
            )
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = 10.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            color = if (enabled) UpscalerColors.Text else UpscalerColors.Weak,
            fontFamily = FontFamily.Monospace,
            fontSize = 11.sp,
            fontWeight = FontWeight.SemiBold,
            letterSpacing = 0.4.sp,
        )
    }
}
