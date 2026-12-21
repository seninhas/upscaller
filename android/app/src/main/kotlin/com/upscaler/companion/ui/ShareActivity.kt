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
import androidx.compose.foundation.shape.CircleShape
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
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.IngestMode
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
                        shape = RoundedCornerShape(topStart = 24.dp, topEnd = 24.dp),
                        color = UpscalerColors.Surface,
                        border = BorderStroke(1.dp, UpscalerColors.Border),
                    ) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .navigationBarsPadding()
                                .padding(horizontal = 20.dp, vertical = 12.dp),
                            verticalArrangement = Arrangement.spacedBy(14.dp),
                        ) {
                            // Drag handle
                            Box(
                                modifier = Modifier
                                    .align(Alignment.CenterHorizontally)
                                    .width(38.dp)
                                    .height(4.dp)
                                    .clip(CircleShape)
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
                                    Text(
                                        "Send to Upscaler PC",
                                        color = UpscalerColors.Text,
                                        fontWeight = FontWeight.SemiBold,
                                        fontSize = 18.sp,
                                    )
                                }
                                val (badgeText, badgeColor) = when {
                                    !cfg.isPaired -> "Not paired" to UpscalerColors.Warn
                                    pcOnline == true -> "PC on Wi-Fi" to UpscalerColors.Good
                                    pcOnline == false -> "Offline · queues" to UpscalerColors.Warn
                                    else -> "Checking…" to UpscalerColors.Weak
                                }
                                StatusPill(text = badgeText, color = badgeColor, dot = true)
                            }

                            if (sharedUrls.isNotEmpty()) {
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .clip(RoundedCornerShape(12.dp))
                                        .background(UpscalerColors.Raised)
                                        .padding(12.dp),
                                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Box(
                                        modifier = Modifier
                                            .size(36.dp)
                                            .clip(RoundedCornerShape(10.dp))
                                            .background(UpscalerColors.Accent.copy(alpha = 0.16f)),
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        Icon(Icons.Default.Link, contentDescription = null, tint = UpscalerColors.AccentHi, modifier = Modifier.size(20.dp))
                                    }
                                    Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                        Text(
                                            if (sharedUrls.size == 1) "Web link" else "${sharedUrls.size} web links",
                                            color = UpscalerColors.Weak,
                                            fontSize = 11.sp,
                                            fontWeight = FontWeight.Medium,
                                        )
                                        Text(
                                            sharedUrls.first(),
                                            color = UpscalerColors.Text,
                                            fontSize = 13.sp,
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
                                        .clip(RoundedCornerShape(12.dp))
                                        .background(UpscalerColors.Raised)
                                        .padding(12.dp),
                                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Box(
                                        modifier = Modifier
                                            .size(36.dp)
                                            .clip(RoundedCornerShape(10.dp))
                                            .background(UpscalerColors.Accent.copy(alpha = 0.16f)),
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        Icon(Icons.Default.PhotoLibrary, contentDescription = null, tint = UpscalerColors.AccentHi, modifier = Modifier.size(20.dp))
                                    }
                                    Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                        Text(
                                            if (sharedUris.size == 1) "1 photo or video" else "${sharedUris.size} photos / videos",
                                            color = UpscalerColors.Text,
                                            fontWeight = FontWeight.Medium,
                                            fontSize = 14.sp,
                                        )
                                        Text(
                                            if (pcOnline == true) "Streams original quality over Wi-Fi." else "Staged safely on-device until you return to Wi-Fi.",
                                            color = UpscalerColors.Weak,
                                            fontSize = 12.sp,
                                        )
                                    }
                                }
                            }

                            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                                SectionLabel("Action on PC")
                                SegmentedModeBar(selected = mode, onSelect = { mode = it })
                                Text(mode.blurb, color = UpscalerColors.Weak, fontSize = 12.sp)
                            }

                            error?.let {
                                Text(it, color = UpscalerColors.Bad, fontSize = 12.sp)
                            }

                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                OutlinedButton(
                                    modifier = Modifier.weight(1f).height(46.dp),
                                    shape = RoundedCornerShape(12.dp),
                                    border = BorderStroke(1.dp, UpscalerColors.Border),
                                    enabled = !busy,
                                    onClick = { finish() },
                                ) {
                                    Text("Cancel", color = UpscalerColors.Text)
                                }
                                Button(
                                    modifier = Modifier.weight(2f).height(46.dp),
                                    shape = RoundedCornerShape(12.dp),
                                    colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent),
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
                                                    "Sending $total item(s) to ${cfg.pcName}"
                                                } else {
                                                    "Queued $total item(s) — will sync on home Wi-Fi"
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
                                        CircularProgressIndicator(strokeWidth = 2.dp, color = Color.White, modifier = Modifier.size(18.dp))
                                    } else {
                                        Text(
                                            if (pcOnline == true) "Send now" else "Queue for Wi-Fi",
                                            color = Color.White,
                                            fontWeight = FontWeight.SemiBold,
                                        )
                                    }
                                }
                            }
                            Spacer(Modifier.height(4.dp))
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
