package com.upscaler.companion.ui

import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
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
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PendingIngestEntity
import com.upscaler.companion.data.ShareTextParser
import com.upscaler.companion.work.IngestWorker
import kotlinx.coroutines.launch

/**
 * Translucent Material 3 bottom-sheet proxy invoked from Android's Share Sheet
 * (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`).
 */
class ShareActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val app = application as UpscalerApp
        val sharedUrls = extractSharedUrls(intent)
        val sharedUris = extractSharedUris(intent)

        if (sharedUrls.isEmpty() && sharedUris.isEmpty()) {
            Toast.makeText(this, "Nothing shareable found for Upscaler", Toast.LENGTH_SHORT).show()
            finish()
            return
        }

        setContent {
            UpscalerTheme {
                val scope = rememberCoroutineScope()
                val cfg = app.vault.current()
                var mode by remember { mutableStateOf(cfg.defaultMode) }
                var pcOnline by remember { mutableStateOf<Boolean?>(null) }
                var busy by remember { mutableStateOf(false) }
                var error by remember { mutableStateOf<String?>(null) }

                LaunchedEffect(Unit) {
                    pcOnline = if (cfg.isPaired) app.api.ping(cfg) else false
                }

                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .clickable(enabled = !busy) { finish() },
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
                            if (sharedUrls.isNotEmpty()) {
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
                                            if (sharedUrls.size == 1) "URL TARGET" else "${sharedUrls.size} URL TARGETS"
                                        )
                                        Text(
                                            text = sharedUrls.first(),
                                            color = UpscalerColors.Text,
                                            fontFamily = FontFamily.Monospace,
                                            fontSize = 12.sp,
                                            maxLines = 2,
                                            overflow = TextOverflow.Ellipsis,
                                        )
                                    }
                                }
                            }

                            if (sharedUris.isNotEmpty()) {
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
                                            text = if (sharedUris.size == 1) "1 MEDIA FILE" else "${sharedUris.size} MEDIA FILES",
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

                            // Mode selector
                            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                SectionHeader("PIPELINE MODE")
                                SegmentedModeBar(
                                    selected = mode,
                                    onSelect = { mode = it },
                                    modifier = Modifier.fillMaxWidth(),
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
                                    onClick = { finish() },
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
                                    enabled = !busy,
                                    onClick = {
                                        busy = true
                                        error = null
                                        scope.launch {
                                            try {
                                                app.vault.updateDefaultMode(mode)
                                                val dao = app.db.dao()
                                                for (url in sharedUrls) {
                                                    if (dao.findByUrl(url) == null) {
                                                        dao.insert(
                                                            PendingIngestEntity(
                                                                kind = PendingIngestEntity.KIND_LINK,
                                                                url = url,
                                                                displayName = url,
                                                                modeWire = mode.wire,
                                                            )
                                                        )
                                                    }
                                                }
                                                for (uri in sharedUris) {
                                                    val entity = MediaStager.stageUri(this@ShareActivity, uri, mode)
                                                    dao.insert(entity)
                                                }
                                                IngestWorker.enqueue(this@ShareActivity)
                                                val total = sharedUrls.size + sharedUris.size
                                                val msg = if (pcOnline == true) {
                                                    "Sent $total item(s) to ${cfg.pcName}"
                                                } else {
                                                    "Staged $total item(s) for Wi-Fi sync"
                                                }
                                                Toast.makeText(this@ShareActivity, msg, Toast.LENGTH_SHORT).show()
                                                finish()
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
                                            text = if (pcOnline == true) "SEND NOW" else "STAGE OFFLINE",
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
        }
    }

    private fun extractSharedUrls(intent: Intent?): List<String> {
        if (intent == null) return emptyList()
        if (intent.action == Intent.ACTION_SEND && intent.type == "text/plain") {
            return ShareTextParser.extractUrls(intent.getStringExtra(Intent.EXTRA_TEXT))
        }
        return emptyList()
    }

    private fun extractSharedUris(intent: Intent?): List<Uri> {
        if (intent == null) return emptyList()
        return when (intent.action) {
            Intent.ACTION_SEND -> {
                val uri = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableExtra(Intent.EXTRA_STREAM)
                }
                listOfNotNull(uri)
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                val list = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM)
                }
                list.orEmpty()
            }
            else -> emptyList()
        }
    }
}
