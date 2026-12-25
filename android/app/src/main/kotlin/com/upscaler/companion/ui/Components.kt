package com.upscaler.companion.ui

import android.content.Context
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.ArrowUpward
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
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
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil.ImageLoader
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.Style
import com.upscaler.companion.data.WishedSize
import okhttp3.OkHttpClient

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
            imageVector = Icons.Default.ArrowUpward,
            contentDescription = null,
            tint = UpscalerColors.OnAccent,
            modifier = Modifier.size(17.dp),
        )
    }
}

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
                .height(32.dp)
                .clip(UpscalerRadii.Sharp)
                .background(UpscalerColors.Bg)
                .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                .clickable(role = Role.DropdownList) { open = true }
                .padding(horizontal = 9.dp),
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
            Icon(Icons.Default.ExpandMore, contentDescription = null, tint = UpscalerColors.Weak, modifier = Modifier.size(16.dp))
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
    Row(
        modifier = modifier
            .height(36.dp)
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
                    .height(30.dp)
                    .clip(UpscalerRadii.InnerSegment)
                    .background(if (active) UpscalerColors.Accent else Color.Transparent)
                    .clickable { onSelect(value) },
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

/**
 * Coil ImageLoader that injects the paired PC's Bearer token for `/api/v1/items/{id}/thumbnail`.
 */
fun rememberAuthedImageLoader(context: Context, config: ServerConfig): ImageLoader {
    val phoneId = (context.applicationContext as UpscalerApp).prefs.phoneId
    val client = OkHttpClient.Builder()
        .addInterceptor { chain ->
            val req = chain.request().newBuilder()
                .header("Authorization", "Bearer ${config.token}")
                .header("X-Phone-Id", phoneId)
                .build()
            chain.proceed(req)
        }
        .build()
    return ImageLoader.Builder(context.applicationContext)
        .okHttpClient(client)
        .crossfade(true)
        .build()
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
