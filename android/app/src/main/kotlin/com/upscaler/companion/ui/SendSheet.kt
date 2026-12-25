package com.upscaler.companion.ui

import android.net.Uri
import android.widget.Toast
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
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.PhotoLibrary
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.LinkRules
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.work.IngestWorker
import kotlinx.coroutines.launch

/**
 * The "send to PC" bottom sheet behind the share sheet and the floating bubble.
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
    val scope = rememberCoroutineScope()
    val cfg by app.vault.config.collectAsState()
    var mode by remember { mutableStateOf(cfg.defaultMode) }
    var pcOnline by remember { mutableStateOf<Boolean?>(null) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    val features by app.prefs.features.collectAsState()
    var choosing by remember { mutableStateOf<String?>(null) }
    val collection = urls.singleOrNull()?.takeIf { openApp == null && uris.isEmpty() && pcOnline == true && canChoose(urls, features) }

    LaunchedEffect(cfg.host, cfg.port, cfg.token) {
        pcOnline = if (cfg.isPaired) app.api.ping(cfg) else false
    }

    var pictures by remember { mutableStateOf(false) }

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
                                imageVector = Icons.Default.Link,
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
                                imageVector = Icons.Default.PhotoLibrary,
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
                                    app.queueLinks(urls, mode)
                                    if (uris.isNotEmpty()) {
                                        val dao = app.db.dao()
                                        for (uri in uris) dao.insert(MediaStager.stageUri(context, uri, mode, app.prefs.wishFor(mode)))
                                        IngestWorker.enqueue(context, IngestWorker.Kind.FILES, byUser = true)
                                    }
                                    val total = urls.size + uris.size
                                    val msg = if (pcOnline == true) {
                                        "Sent $total item(s) to ${cfg.pcName}"
                                    } else {
                                        "Staged $total item(s) for Wi-Fi sync"
                                    }
                                    Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
                                    onClose()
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
