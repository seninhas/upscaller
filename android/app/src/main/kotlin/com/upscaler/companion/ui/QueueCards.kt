package com.upscaler.companion.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.work.WorkInfo
import coil.compose.AsyncImage
import com.upscaler.companion.R
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.MakeRequest
import com.upscaler.companion.data.PcQueueItem
import com.upscaler.companion.data.PendingIngestEntity

@Composable
internal fun OfflineStagedRow(
    item: PendingIngestEntity,
    onRemove: () -> Unit,
) {
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = UpscalerRadii.Sharp,
        color = UpscalerColors.Panel,
        border = BorderStroke(1.dp, UpscalerColors.Border),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 10.dp, vertical = 9.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (item.refused) {
                StatusTag(text = "REFUSED", color = UpscalerColors.Bad)
            } else {
                StatusTag(text = "STAGED", color = UpscalerColors.Warn)
            }
            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(2.dp),
            ) {
                Text(
                    text = item.displayName,
                    color = UpscalerColors.Text,
                    fontWeight = FontWeight.Medium,
                    fontSize = 13.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                val meta = buildList {
                    if (item.isMake) {
                        val kindLabel = item.request?.let { runCatching { MakeRequest.fromJson(it).kind.label.uppercase() }.getOrNull() }
                        add(if (kindLabel != null) "CREATE · $kindLabel" else "PICTURE TO MAKE")
                        if (item.maskPath != null) add("MASK")
                    } else {
                        add(modeShortLabel(item.mode))
                    }
                    if (!item.isLink && item.sizeBytes > 0L) add(Formatters.bytes(item.sizeBytes))
                }.joinToString(" · ")
                Text(
                    text = meta,
                    color = UpscalerColors.Weak,
                    fontFamily = FontFamily.Monospace,
                    fontSize = 10.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                item.lastError?.let {
                    Text(
                        text = it,
                        color = UpscalerColors.Bad,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 10.sp,
                        maxLines = if (item.refused) 4 else 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            Box(
                modifier = Modifier
                    .size(40.dp)
                    .clip(UpscalerRadii.Sharp)
                    .clickable(onClick = onRemove),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = Icons.Default.Close,
                    contentDescription = "Remove staged item",
                    tint = UpscalerColors.Weak,
                    modifier = Modifier.size(18.dp),
                )
            }
        }
    }
}

@Composable
internal fun PcQueueItemCard(
    item: PcQueueItem,
    thumbnailUrl: String?,
    saveState: WorkInfo.State?,
    onStart: () -> Unit,
    onCancel: () -> Unit,
    onRetry: () -> Unit,
    onRemove: () -> Unit,
    onPlay: (() -> Unit)?,
    onSave: () -> Unit,
) {
    val haptic = LocalHapticFeedback.current
    val (stateText, stateColor) = prettyState(item.state)
    val isActive = item.state == "working" || item.state == "downloading"
    val saving = saveState == WorkInfo.State.RUNNING || saveState == WorkInfo.State.ENQUEUED

    val telemetryDetail = remember(item) {
        when (item.state) {
            "working", "downloading" -> buildList {
                if (item.stage.isNotBlank()) add(item.stage.uppercase())
                item.fraction?.let { add("${(it.coerceIn(0f, 1f) * 100f).toInt()}%") }
                item.fps?.let { if (it > 0f) add("${it.toInt()} FPS") }
                item.etaSecs?.let { add(Formatters.duration(it)) }
            }.joinToString(" · ")
            "done" -> buildList {
                if (item.outWidth != null && item.outHeight != null) add("${item.outWidth}×${item.outHeight}")
                (item.outBytes ?: item.fileBytes)?.let { add(Formatters.bytes(it)) }
                if (isEmpty() && item.summary.isNotBlank()) add(item.summary)
            }.joinToString(" · ")
            else -> buildList {
                if (item.width != null && item.height != null) add("${item.width}×${item.height}")
                item.fileBytes?.let { add(Formatters.bytes(it)) }
                if (isEmpty() && item.summary.isNotBlank()) add(item.summary)
            }.joinToString(" · ")
        }
    }

    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = UpscalerRadii.Sharp,
        color = UpscalerColors.Panel,
        border = BorderStroke(1.dp, UpscalerColors.Border),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(10.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                // 68x42dp 4dp-rounded authenticated Coil thumbnail (singleton ImageLoader)
                Box(
                    modifier = Modifier
                        .size(width = 68.dp, height = 42.dp)
                        .clip(UpscalerRadii.Sharp)
                        .background(UpscalerColors.SurfaceAlt)
                        .border(1.dp, UpscalerColors.Divider, UpscalerRadii.Sharp),
                    contentAlignment = Alignment.Center,
                ) {
                    if (item.hasThumbnail && !thumbnailUrl.isNullOrBlank()) {
                        AsyncImage(
                            model = thumbnailUrl,
                            contentDescription = null,
                            contentScale = ContentScale.Crop,
                            modifier = Modifier.fillMaxSize(),
                        )
                    } else {
                        Icon(
                            painter = painterResource(if (item.kind == "image") R.drawable.ic_photo_library else R.drawable.ic_link),
                            contentDescription = null,
                            tint = UpscalerColors.Weak,
                            modifier = Modifier.size(18.dp),
                        )
                    }
                }

                // Title + monospace telemetry line
                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(3.dp),
                ) {
                    Text(
                        text = item.name,
                        color = UpscalerColors.Text,
                        fontWeight = FontWeight.Medium,
                        fontSize = 13.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = buildAnnotatedString {
                            withStyle(SpanStyle(color = stateColor, fontWeight = FontWeight.SemiBold)) {
                                append(stateText)
                            }
                            if (telemetryDetail.isNotBlank()) {
                                withStyle(SpanStyle(color = UpscalerColors.Weak)) {
                                    append(" · ")
                                    append(telemetryDetail)
                                }
                            }
                        },
                        fontFamily = FontFamily.Monospace,
                        fontSize = 10.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                // Right-side concise action button + compact trash icon
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    when {
                        item.hasOutput -> {
                            onPlay?.let { CompactActionButton(label = if (item.kind == "image") "VIEW" else "PLAY", accent = false, onClick = it) }
                            CompactActionButton(
                                label = when (saveState) {
                                    WorkInfo.State.RUNNING, WorkInfo.State.ENQUEUED -> "…"
                                    WorkInfo.State.SUCCEEDED -> "SAVED"
                                    else -> "SAVE"
                                },
                                accent = true,
                                enabled = !saving,
                                onClick = onSave,
                            )
                        }
                        item.state == "ready" -> {
                            CompactActionButton(
                                label = "RUN",
                                accent = false,
                                onClick = onStart,
                            )
                        }
                        item.state == "failed" || item.state == "download_failed" -> {
                            CompactActionButton(
                                label = "RETRY",
                                accent = false,
                                onClick = onRetry,
                            )
                        }
                        item.state == "working" || item.state == "downloading" || item.state == "queued" -> {
                            CompactActionButton(
                                label = "STOP",
                                accent = false,
                                onClick = onCancel,
                            )
                        }
                    }
                    Box(
                        modifier = Modifier
                            .size(40.dp)
                            .clip(UpscalerRadii.Sharp)
                            .clickable {
                                haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                                onRemove()
                            },
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = Icons.Default.Delete,
                            contentDescription = "Delete item",
                            tint = UpscalerColors.Weak,
                            modifier = Modifier.size(18.dp),
                        )
                    }
                }
            }

            if (isActive) {
                UpscalerProgressBar(item.fraction)
            }

            item.error?.takeIf { it.isNotBlank() }?.let { err ->
                Text(
                    text = err,
                    color = UpscalerColors.Bad,
                    fontFamily = FontFamily.Monospace,
                    fontSize = 10.sp,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}
