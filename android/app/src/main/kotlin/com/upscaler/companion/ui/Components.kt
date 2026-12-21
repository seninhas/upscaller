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
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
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
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil.ImageLoader
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.ServerConfig
import okhttp3.OkHttpClient

/**
 * Shared UI building blocks matching the desktop Upscaler dark palette (`theme.rs`).
 */
@Composable
fun BrandMark(modifier: Modifier = Modifier) {
    Box(
        modifier = modifier
            .size(30.dp)
            .clip(RoundedCornerShape(8.dp))
            .background(UpscalerColors.Accent),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            imageVector = Icons.Default.ArrowUpward,
            contentDescription = null,
            tint = Color.White,
            modifier = Modifier.size(18.dp),
        )
    }
}

@Composable
fun UpscalerCard(
    modifier: Modifier = Modifier,
    content: @Composable ColumnScope.() -> Unit,
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(16.dp),
        color = UpscalerColors.Surface,
        border = BorderStroke(1.dp, UpscalerColors.Border),
    ) {
        Column(
            modifier = Modifier.padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
            content = content,
        )
    }
}

@Composable
fun StatusPill(
    text: String,
    color: Color,
    dot: Boolean = false,
    modifier: Modifier = Modifier,
) {
    Row(
        modifier = modifier
            .clip(CircleShape)
            .background(color.copy(alpha = 0.16f))
            .padding(horizontal = 10.dp, vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        if (dot) {
            Box(
                modifier = Modifier
                    .size(7.dp)
                    .clip(CircleShape)
                    .background(color)
            )
        }
        Text(
            text = text,
            color = color,
            fontSize = 12.sp,
            fontWeight = FontWeight.Medium,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
fun SectionLabel(text: String, modifier: Modifier = Modifier) {
    Text(
        text = text.uppercase(),
        color = UpscalerColors.Weak,
        fontSize = 11.sp,
        fontWeight = FontWeight.SemiBold,
        letterSpacing = 0.8.sp,
        modifier = modifier,
    )
}

/**
 * Full-width segmented pill bar matching the desktop app's `theme::segmented`.
 */
@Composable
fun SegmentedModeBar(
    selected: IngestMode,
    onSelect: (IngestMode) -> Unit,
    modifier: Modifier = Modifier,
) {
    Row(
        modifier = modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(UpscalerColors.Bg)
            .border(1.dp, UpscalerColors.Border, RoundedCornerShape(12.dp))
            .padding(4.dp),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        IngestMode.entries.forEach { mode ->
            val active = mode == selected
            Box(
                modifier = Modifier
                    .weight(1f)
                    .height(38.dp)
                    .clip(RoundedCornerShape(9.dp))
                    .background(if (active) UpscalerColors.Accent else Color.Transparent)
                    .clickable { onSelect(mode) },
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = mode.label,
                    color = if (active) Color.White else UpscalerColors.Text,
                    fontSize = 13.sp,
                    fontWeight = if (active) FontWeight.SemiBold else FontWeight.Normal,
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
    val client = OkHttpClient.Builder()
        .addInterceptor { chain ->
            val req = chain.request().newBuilder()
                .header("Authorization", "Bearer ${config.token}")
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
    "download_waiting" -> "Waiting" to UpscalerColors.Weak
    "downloading" -> "Downloading" to UpscalerColors.AccentHi
    "download_failed" -> "Download failed" to UpscalerColors.Bad
    "analysing" -> "Reading" to UpscalerColors.Weak
    "unusable" -> "Unusable" to UpscalerColors.Bad
    "ready" -> "Ready" to UpscalerColors.Text
    "queued" -> "Queued" to UpscalerColors.AccentHi
    "working" -> "Upscaling" to UpscalerColors.AccentHi
    "done" -> "Done" to UpscalerColors.Good
    "failed" -> "Failed" to UpscalerColors.Bad
    else -> state.replace('_', ' ') to UpscalerColors.Weak
}
