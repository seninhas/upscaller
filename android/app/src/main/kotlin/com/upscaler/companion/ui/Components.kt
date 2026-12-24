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
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil.ImageLoader
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.ServerConfig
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

/**
 * Sharp 4dp industrial segmented track (`DL ONLY` | `QUEUE` | `UPSCALE`) matching desktop `theme::segmented`.
 */
@Composable
fun SegmentedModeBar(
    selected: IngestMode,
    onSelect: (IngestMode) -> Unit,
    modifier: Modifier = Modifier,
) {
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
        OrderedModes.forEach { (mode, label) ->
            val active = mode == selected
            Box(
                modifier = Modifier
                    .weight(1f)
                    .height(30.dp)
                    .clip(UpscalerRadii.InnerSegment)
                    .background(if (active) UpscalerColors.Accent else Color.Transparent)
                    .clickable { onSelect(mode) },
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
