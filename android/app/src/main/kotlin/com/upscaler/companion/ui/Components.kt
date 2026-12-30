package com.upscaler.companion.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TextFieldColors
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.PresetSummary
import com.upscaler.companion.data.Style
import com.upscaler.companion.data.WishedSize

/**
 * Shared M3 · Cold Steel + Signal Red UI building blocks (1:1 parity with desktop `theme.rs`).
 */
@Composable
fun BrandMark(modifier: Modifier = Modifier) {
    Box(
        modifier = modifier
            .size(28.dp)
            .clip(UpscalerRadii.Sharp)
            .background(UpscalerColors.Accent),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            painter = painterResource(R.drawable.ic_arrow_upward),
            contentDescription = null,
            tint = UpscalerColors.OnAccent,
            modifier = Modifier.size(17.dp),
        )
    }
}

@Composable
fun UpscalerTopBar(
    title: String,
    onBack: () -> Unit,
    navigationIcon: ImageVector = Icons.AutoMirrored.Filled.ArrowBack,
    navigationDescription: String = "Back",
    actions: @Composable RowScope.() -> Unit = {},
) {
    Surface(color = UpscalerColors.Panel) {
        Column(Modifier.fillMaxWidth().statusBarsPadding()) {
            Row(
                Modifier.fillMaxWidth().height(54.dp).padding(end = 12.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                IconButton(onClick = onBack) {
                    Icon(navigationIcon, contentDescription = navigationDescription, tint = UpscalerColors.Text)
                }
                Text(
                    text = title,
                    color = UpscalerColors.Text,
                    fontWeight = FontWeight.Bold,
                    fontSize = 16.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                actions()
            }
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
        }
    }
}

@Composable
fun UpscalerProgressBar(
    fraction: Float?,
    modifier: Modifier = Modifier,
) {
    val barModifier = modifier
        .fillMaxWidth()
        .height(3.dp)
        .clip(RoundedCornerShape(1.dp))
    if (fraction == null) {
        LinearProgressIndicator(
            modifier = barModifier,
            color = UpscalerColors.Accent,
            trackColor = UpscalerColors.Divider,
        )
    } else {
        LinearProgressIndicator(
            progress = { fraction.coerceIn(0f, 1f) },
            modifier = barModifier,
            color = UpscalerColors.Accent,
            trackColor = UpscalerColors.Divider,
            gapSize = 0.dp,
            drawStopIndicator = {},
        )
    }
}

@Composable
fun UpscalerSwitchRow(
    title: String,
    text: String,
    checked: Boolean,
    enabled: Boolean = true,
    onChange: (Boolean) -> Unit,
    more: @Composable () -> Unit = {},
) {
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = UpscalerRadii.Sharp,
        color = UpscalerColors.Bg,
        border = BorderStroke(1.dp, UpscalerColors.Border),
    ) {
        Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth().toggleable(value = checked, enabled = enabled, role = Role.Switch, onValueChange = onChange),
                horizontalArrangement = Arrangement.spacedBy(12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(title, color = UpscalerColors.Text, fontWeight = FontWeight.Medium, fontSize = 13.sp)
                    Text(text, color = UpscalerColors.Weak, fontSize = 11.sp, lineHeight = 15.sp)
                }
                Switch(
                    checked = checked,
                    onCheckedChange = null,
                    enabled = enabled,
                    colors = SwitchDefaults.colors(checkedTrackColor = UpscalerColors.Accent),
                )
            }
            more()
        }
    }
}

@Composable
fun upscalerTextFieldColors(containerColor: Color = UpscalerColors.Bg): TextFieldColors =
    OutlinedTextFieldDefaults.colors(
        focusedBorderColor = UpscalerColors.Accent,
        unfocusedBorderColor = UpscalerColors.Border,
        focusedContainerColor = containerColor,
        unfocusedContainerColor = containerColor,
        focusedTextColor = UpscalerColors.Text,
        unfocusedTextColor = UpscalerColors.Text,
        focusedLabelColor = UpscalerColors.Accent,
        unfocusedLabelColor = UpscalerColors.Weak,
        cursorColor = UpscalerColors.Accent,
    )

@Composable
fun UpscalerCard(
    modifier: Modifier = Modifier,
    contentPadding: PaddingValues = PaddingValues(12.dp),
    content: @Composable ColumnScope.() -> Unit,
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = UpscalerRadii.Sharp,
        color = UpscalerColors.Panel,
        border = BorderStroke(1.dp, UpscalerColors.Border),
    ) {
        Column(
            modifier = Modifier.padding(contentPadding),
            verticalArrangement = Arrangement.spacedBy(8.dp),
            content = content,
        )
    }
}

@Composable
fun StatusTag(
    text: String,
    color: Color,
    modifier: Modifier = Modifier,
    dot: Boolean = false,
    borderColor: Color = color.copy(alpha = 0.55f),
    backgroundColor: Color = color.copy(alpha = 0.14f),
) {
    Row(
        modifier = modifier
            .clip(UpscalerRadii.Sharp)
            .background(backgroundColor)
            .border(1.dp, borderColor, UpscalerRadii.Sharp)
            .padding(horizontal = 7.dp, vertical = 3.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(5.dp),
    ) {
        if (dot) {
            Box(
                modifier = Modifier
                    .size(6.dp)
                    .clip(CircleShape)
                    .background(color)
            )
        }
        Text(
            text = text.uppercase(),
            color = color,
            fontFamily = FontFamily.Monospace,
            fontSize = 10.sp,
            fontWeight = FontWeight.SemiBold,
            letterSpacing = 0.5.sp,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
fun SectionHeader(text: String, modifier: Modifier = Modifier, color: Color = UpscalerColors.Weak) {
    Text(
        text = text.uppercase(),
        color = color,
        fontFamily = FontFamily.Monospace,
        fontSize = 11.sp,
        fontWeight = FontWeight.SemiBold,
        letterSpacing = 0.8.sp,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
        modifier = modifier,
    )
}

@Composable
internal fun CompactActionButton(
    label: String,
    accent: Boolean,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    val bg = when {
        accent && enabled -> UpscalerColors.Accent
        accent -> UpscalerColors.AccentSoft
        else -> UpscalerColors.SurfaceAlt
    }
    val borderColor = when {
        accent && enabled -> UpscalerColors.Accent
        else -> UpscalerColors.Border
    }
    val textColor = when {
        accent && enabled -> UpscalerColors.OnAccent
        enabled -> UpscalerColors.Text
        else -> UpscalerColors.Weak
    }
    Box(
        modifier = Modifier
            .heightIn(min = 36.dp)
            .clip(UpscalerRadii.Sharp)
            .background(bg)
            .border(1.dp, borderColor, UpscalerRadii.Sharp)
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = 10.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            color = textColor,
            fontFamily = FontFamily.Monospace,
            fontSize = 10.sp,
            fontWeight = FontWeight.Bold,
            letterSpacing = 0.5.sp,
        )
    }
}

private val OrderedModes: List<Pair<IngestMode, String>> = listOf(
    IngestMode.DOWNLOAD_ONLY to "DL ONLY",
    IngestMode.QUEUE to "QUEUE",
    IngestMode.UPSCALE to "UPSCALE",
)

fun modeShortLabel(mode: IngestMode): String = when (mode) {
    IngestMode.DOWNLOAD_ONLY -> "DL ONLY"
    IngestMode.QUEUE -> "QUEUE"
    IngestMode.UPSCALE -> "UPSCALE"
}

/** Style and size for Auto-upscale. Where there is nothing to choose, it isn't there. */
@Composable
fun WishBar(app: UpscalerApp, mode: IngestMode, modifier: Modifier = Modifier) {
    val features by app.prefs.features.collectAsState()
    val wish by app.prefs.wish.collectAsState()
    if (!AppPrefs.offersWishes(mode, features)) return
    Row(modifier = modifier, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        WishButton("STYLE", Style.entries, wish.style, Style::label, Modifier.weight(1f)) { app.prefs.setWish(wish.copy(style = it)) }
        WishButton("SIZE", WishedSize.entries, wish.size, WishedSize::label, Modifier.weight(1f)) { app.prefs.setWish(wish.copy(size = it)) }
    }
}

/**
 * Media-filtered offline-cached named `PRESET` chips. Shown only when the paired PC advertises
 * `"presets"` and at least one preset matches [mediaFilter]; works seamlessly offline on cellular.
 */
@Composable
fun PresetChipBar(
    app: UpscalerApp,
    mode: IngestMode,
    mediaFilter: String? = null,
    selectedPresetId: String?,
    onSelect: (String?) -> Unit,
    modifier: Modifier = Modifier,
) {
    if (mode == IngestMode.DOWNLOAD_ONLY) return
    val features by app.prefs.features.collectAsState()
    val allPresets by app.prefs.presets.collectAsState()
    if (AppPrefs.PRESETS !in features) return
    val matching = remember(allPresets, mediaFilter) {
        allPresets.filter { it.matchesMedia(mediaFilter) }
    }
    if (matching.isEmpty()) return

    Column(modifier = modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(5.dp)) {
        SectionHeader("PRESET")
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .horizontalScroll(rememberScrollState()),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            PresetChip(
                label = "DEFAULT",
                selected = selectedPresetId == null || matching.none { it.id == selectedPresetId },
                hdr = false,
                onClick = { onSelect(null) },
            )
            matching.forEach { preset ->
                PresetChip(
                    label = preset.name,
                    selected = selectedPresetId == preset.id,
                    hdr = preset.hdrCompatible,
                    onClick = { onSelect(if (selectedPresetId == preset.id) null else preset.id) },
                )
            }
        }
    }
}

@Composable
private fun PresetChip(
    label: String,
    selected: Boolean,
    hdr: Boolean,
    onClick: () -> Unit,
) {
    val bg = if (selected) UpscalerColors.Accent else UpscalerColors.Bg
    val border = if (selected) UpscalerColors.Accent else UpscalerColors.Border
    val fg = if (selected) UpscalerColors.OnAccent else UpscalerColors.Text
    Row(
        modifier = Modifier
            .heightIn(min = 36.dp)
            .clip(UpscalerRadii.Sharp)
            .background(bg)
            .border(1.dp, border, UpscalerRadii.Sharp)
            .clickable(onClick = onClick)
            .padding(horizontal = 10.dp),
        horizontalArrangement = Arrangement.spacedBy(5.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = label.uppercase(),
            color = fg,
            fontFamily = FontFamily.Monospace,
            fontSize = 10.sp,
            fontWeight = if (selected) FontWeight.Bold else FontWeight.SemiBold,
            letterSpacing = 0.4.sp,
            maxLines = 1,
        )
        if (hdr) {
            Text(
                text = "HDR",
                color = if (selected) UpscalerColors.OnAccent else UpscalerColors.Good,
                fontFamily = FontFamily.Monospace,
                fontSize = 9.sp,
                fontWeight = FontWeight.Bold,
            )
        }
    }
}

@Composable
private fun <T> WishButton(what: String, all: List<T>, chosen: T?, label: (T) -> String, modifier: Modifier, onChoose: (T?) -> Unit) = ChoiceButton(
    text = "$what · ${chosen?.let(label)?.uppercase() ?: "AUTO"}",
    all = listOf(null) + all,
    chosen = chosen,
    label = { it?.let(label) ?: "As your PC suggests" },
    usual = chosen == null,
    modifier = modifier,
    onChoose = onChoose,
)

/** A button that opens a list to choose from; paler while the [usual] is chosen. */
@Composable
internal fun <T> ChoiceButton(text: String, all: List<T>, chosen: T, label: (T) -> String, usual: Boolean, modifier: Modifier, onChoose: (T) -> Unit) {
    var open by remember { mutableStateOf(false) }
    Box(modifier) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = 40.dp)
                .clip(UpscalerRadii.Sharp)
                .background(UpscalerColors.Bg)
                .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                .clickable(role = Role.DropdownList) { open = true }
                .padding(horizontal = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = text,
                color = if (usual) UpscalerColors.Weak else UpscalerColors.Text,
                fontFamily = FontFamily.Monospace,
                fontSize = 11.sp,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            Icon(
                painter = painterResource(R.drawable.ic_expand_more),
                contentDescription = null,
                tint = UpscalerColors.Weak,
                modifier = Modifier.size(16.dp),
            )
        }
        DropdownMenu(expanded = open, onDismissRequest = { open = false }, containerColor = UpscalerColors.SurfaceAlt) {
            all.forEach { x ->
                DropdownMenuItem(
                    text = {
                        Text(
                            label(x),
                            color = if (x == chosen) UpscalerColors.Accent else UpscalerColors.Text,
                            fontSize = 13.sp,
                        )
                    },
                    onClick = {
                        open = false
                        onChoose(x)
                    },
                )
            }
        }
    }
}

/**
 * Sharp 4dp industrial segmented track (`DL ONLY` | `QUEUE` | `UPSCALE`) matching desktop `theme::segmented`.
 */
@Composable
fun SegmentedModeBar(
    selected: IngestMode,
    onSelect: (IngestMode) -> Unit,
    modifier: Modifier = Modifier,
) = Segments(OrderedModes, selected, modifier, onSelect)

/** A few choices side by side, one of them taken. */
@Composable
internal fun <T> Segments(all: List<Pair<T, String>>, selected: T, modifier: Modifier = Modifier, onSelect: (T) -> Unit) {
    val haptic = LocalHapticFeedback.current
    Row(
        modifier = modifier
            .height(40.dp)
            .clip(UpscalerRadii.Sharp)
            .background(UpscalerColors.Bg)
            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
            .padding(3.dp),
        horizontalArrangement = Arrangement.spacedBy(3.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        all.forEach { (value, label) ->
            val active = value == selected
            Box(
                modifier = Modifier
                    .weight(1f)
                    .height(34.dp)
                    .clip(UpscalerRadii.InnerSegment)
                    .background(if (active) UpscalerColors.Accent else Color.Transparent)
                    .clickable {
                        if (!active) haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        onSelect(value)
                    },
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = label,
                    color = if (active) UpscalerColors.OnAccent else UpscalerColors.Weak,
                    fontFamily = FontFamily.Monospace,
                    fontSize = 11.sp,
                    fontWeight = if (active) FontWeight.Bold else FontWeight.Medium,
                    letterSpacing = 0.4.sp,
                    textAlign = TextAlign.Center,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

/** Horizontally scrollable industrial tab strip so 5+ choices never truncate on 360dp phones. */
@Composable
internal fun <T> ScrollableSegments(all: List<Pair<T, String>>, selected: T, modifier: Modifier = Modifier, onSelect: (T) -> Unit) {
    val haptic = LocalHapticFeedback.current
    Row(
        modifier = modifier
            .fillMaxWidth()
            .height(40.dp)
            .clip(UpscalerRadii.Sharp)
            .background(UpscalerColors.Bg)
            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
            .horizontalScroll(rememberScrollState())
            .padding(3.dp),
        horizontalArrangement = Arrangement.spacedBy(3.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        all.forEach { (value, label) ->
            val active = value == selected
            Box(
                modifier = Modifier
                    .widthIn(min = 72.dp)
                    .height(34.dp)
                    .clip(UpscalerRadii.InnerSegment)
                    .background(if (active) UpscalerColors.Accent else Color.Transparent)
                    .clickable {
                        if (!active) haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                        onSelect(value)
                    }
                    .padding(horizontal = 12.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = label,
                    color = if (active) UpscalerColors.OnAccent else UpscalerColors.Weak,
                    fontFamily = FontFamily.Monospace,
                    fontSize = 11.sp,
                    fontWeight = if (active) FontWeight.Bold else FontWeight.Medium,
                    letterSpacing = 0.4.sp,
                    textAlign = TextAlign.Center,
                    maxLines = 1,
                    softWrap = false,
                )
            }
        }
    }
}

/** Concise industrial confirmation dialog for destructive actions (UNPAIR, DELETE, REMOVE). */
@Composable
internal fun ConfirmActionDialog(
    title: String,
    message: String,
    confirmLabel: String,
    onConfirm: () -> Unit,
    onDismiss: () -> Unit,
) {
    val haptic = LocalHapticFeedback.current
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = UpscalerColors.Panel,
        titleContentColor = UpscalerColors.Text,
        textContentColor = UpscalerColors.Weak,
        title = {
            Text(
                text = title.uppercase(),
                fontFamily = FontFamily.Monospace,
                fontWeight = FontWeight.Bold,
                fontSize = 14.sp,
                letterSpacing = 0.6.sp,
            )
        },
        text = {
            Text(
                text = message,
                color = UpscalerColors.Weak,
                fontSize = 13.sp,
                lineHeight = 18.sp,
            )
        },
        confirmButton = {
            TextButton(
                onClick = {
                    haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                    onConfirm()
                },
            ) {
                Text(
                    text = confirmLabel.uppercase(),
                    color = UpscalerColors.Bad,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.Bold,
                    fontSize = 12.sp,
                )
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(
                    text = "CANCEL",
                    color = UpscalerColors.Text,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.SemiBold,
                    fontSize = 12.sp,
                )
            }
        },
    )
}

fun prettyState(state: String): Pair<String, Color> = when (state) {
    "download_waiting" -> "WAIT" to UpscalerColors.Weak
    "downloading" -> "DL" to UpscalerColors.Accent
    "download_failed" -> "DL FAIL" to UpscalerColors.Bad
    "analysing" -> "SCAN" to UpscalerColors.Weak
    "unusable" -> "ERR" to UpscalerColors.Bad
    "ready" -> "READY" to UpscalerColors.Text
    "queued" -> "QUEUED" to UpscalerColors.Warn
    "working" -> "RUN" to UpscalerColors.Accent
    "done" -> "DONE" to UpscalerColors.Good
    "failed" -> "FAIL" to UpscalerColors.Bad
    else -> state.replace('_', ' ').uppercase() to UpscalerColors.Weak
}
