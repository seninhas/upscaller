package com.upscaler.companion.ui

import android.content.Intent
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.List
import androidx.compose.material.icons.filled.CloudUpload
import androidx.compose.material.icons.filled.Computer
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.PhotoLibrary
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Stop
import androidx.compose.material.icons.filled.Visibility
import androidx.compose.material.icons.filled.VisibilityOff
import androidx.compose.material.icons.filled.Wifi
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationBarItemDefaults
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil.compose.AsyncImage
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.LinkInfo
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PairingUri
import com.upscaler.companion.data.PcHealth
import com.upscaler.companion.data.PcQueueItem
import com.upscaler.companion.data.PendingIngestEntity
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.ShareTextParser
import com.upscaler.companion.work.GallerySaver
import com.upscaler.companion.work.IngestWorker
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        handlePairingIntent(intent)
        setContent {
            UpscalerTheme {
                CompanionRoot(app = application as UpscalerApp)
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handlePairingIntent(intent)
    }

    private fun handlePairingIntent(intent: Intent?) {
        val data = intent?.dataString ?: return
        val parsed = PairingUri.parse(data) ?: return
        val app = application as UpscalerApp
        app.vault.save(
            ServerConfig(
                host = parsed.host,
                port = parsed.port,
                token = parsed.token,
                pcName = parsed.name,
                defaultMode = app.vault.current().defaultMode,
            )
        )
        IngestWorker.enqueue(this)
        Toast.makeText(this, "Paired with ${parsed.name}", Toast.LENGTH_SHORT).show()
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun CompanionRoot(app: UpscalerApp) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val config by app.vault.config.collectAsState()
    val pending by app.db.dao().observeAll().collectAsState(initial = emptyList())
    val discovered by app.discovery.found.collectAsState()

    var tab by remember { mutableIntStateOf(0) }
    var pcItems by remember { mutableStateOf<List<PcQueueItem>>(emptyList()) }
    var health by remember { mutableStateOf<PcHealth?>(null) }
    var sseConnected by remember { mutableStateOf(false) }
    var sseRetryTick by remember { mutableIntStateOf(0) }
    val isOnline = sseConnected || health != null
    val imageLoader = remember(config.token) { rememberAuthedImageLoader(context, config) }

    DisposableEffect(config.pcName, config.isPaired) {
        app.discovery.start { pc ->
            val cur = app.vault.current()
            if (cur.isPaired && cur.pcName.equals(pc.name, ignoreCase = true) && (cur.host != pc.host || cur.port != pc.port)) {
                app.vault.updateHost(pc.host, pc.port)
                IngestWorker.enqueue(context)
            }
        }
        onDispose { app.discovery.stop() }
    }

    DisposableEffect(config.host, config.port, config.token, sseRetryTick) {
        var source: okhttp3.sse.EventSource? = null
        if (config.isPaired && LanGuard.isPrivateLanHost(config.host)) {
            scope.launch {
                health = runCatching { app.api.health(config) }.getOrNull()
                if (health != null && pending.isNotEmpty()) {
                    IngestWorker.enqueue(context)
                }
            }
            source = app.api.subscribeEvents(
                cfg = config,
                onSnapshot = { items -> pcItems = items },
                onUpdated = { updated ->
                    pcItems = if (pcItems.any { it.id == updated.id }) {
                        pcItems.map { if (it.id == updated.id) updated else it }
                    } else {
                        pcItems + updated
                    }
                },
                onRemoved = { id -> pcItems = pcItems.filterNot { it.id == id } },
                onStateChanged = { connected ->
                    sseConnected = connected
                    if (!connected) {
                        scope.launch {
                            delay(4000)
                            sseRetryTick++
                        }
                    }
                },
            )
        } else {
            health = null
            pcItems = emptyList()
            sseConnected = false
        }
        onDispose { source?.cancel() }
    }

    val totalCount = pending.size + pcItems.size

    Scaffold(
        containerColor = UpscalerColors.Bg,
        topBar = {
            Column {
                TopAppBar(
                    colors = TopAppBarDefaults.topAppBarColors(containerColor = UpscalerColors.Sidebar),
                    title = {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(10.dp),
                        ) {
                            BrandMark()
                            Column {
                                Text(
                                    "Upscaler",
                                    color = UpscalerColors.Text,
                                    fontWeight = FontWeight.SemiBold,
                                    fontSize = 17.sp,
                                )
                                Text(
                                    if (config.isPaired) (health?.hostName ?: config.pcName) else "Not paired",
                                    color = UpscalerColors.Weak,
                                    fontSize = 12.sp,
                                )
                            }
                        }
                    },
                    actions = {
                        val (pillText, pillColor) = when {
                            !config.isPaired -> "Pair PC" to UpscalerColors.Warn
                            isOnline -> "Wi-Fi Online" to UpscalerColors.Good
                            else -> "Offline" to UpscalerColors.Weak
                        }
                        StatusPill(
                            text = pillText,
                            color = pillColor,
                            dot = true,
                            modifier = Modifier.clickable { tab = 2 },
                        )
                        IconButton(onClick = {
                            scope.launch {
                                health = runCatching { app.api.health(config) }.getOrNull()
                                pcItems = runCatching { app.api.items(config) }.getOrDefault(pcItems)
                                if (pending.isNotEmpty()) IngestWorker.enqueue(context)
                            }
                        }) {
                            Icon(Icons.Default.Refresh, contentDescription = "Refresh", tint = UpscalerColors.Weak)
                        }
                    }
                )
                HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
            }
        },
        bottomBar = {
            Column {
                HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
                NavigationBar(containerColor = UpscalerColors.Sidebar, tonalElevation = 0.dp) {
                    val itemColors = NavigationBarItemDefaults.colors(
                        selectedIconColor = UpscalerColors.AccentHi,
                        selectedTextColor = UpscalerColors.Text,
                        indicatorColor = UpscalerColors.Accent.copy(alpha = 0.18f),
                        unselectedIconColor = UpscalerColors.Weak,
                        unselectedTextColor = UpscalerColors.Weak,
                    )
                    NavigationBarItem(
                        selected = tab == 0,
                        onClick = { tab = 0 },
                        colors = itemColors,
                        icon = {
                            BadgedBox(badge = {
                                if (totalCount > 0) {
                                    Badge(containerColor = UpscalerColors.Accent, contentColor = Color.White) {
                                        Text("$totalCount")
                                    }
                                }
                            }) {
                                Icon(Icons.AutoMirrored.Filled.List, contentDescription = null)
                            }
                        },
                        label = { Text("Queue") },
                    )
                    NavigationBarItem(
                        selected = tab == 1,
                        onClick = { tab = 1 },
                        colors = itemColors,
                        icon = { Icon(Icons.Default.CloudUpload, contentDescription = null) },
                        label = { Text("Ingest") },
                    )
                    NavigationBarItem(
                        selected = tab == 2,
                        onClick = { tab = 2 },
                        colors = itemColors,
                        icon = { Icon(Icons.Default.Computer, contentDescription = null) },
                        label = { Text("PC") },
                    )
                }
            }
        }
    ) { pad ->
        Box(modifier = Modifier.fillMaxSize().padding(pad)) {
            when (tab) {
                0 -> QueueTab(app, config, pending, pcItems, isOnline, imageLoader, onGoIngest = { tab = 1 })
                1 -> IngestTab(app, config, isOnline, pending.size)
                2 -> PcTab(app, config, health, isOnline, discovered)
            }
        }
    }
}

@Composable
private fun QueueTab(
    app: UpscalerApp,
    config: ServerConfig,
    pending: List<PendingIngestEntity>,
    pcItems: List<PcQueueItem>,
    online: Boolean,
    imageLoader: coil.ImageLoader,
    onGoIngest: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    LazyColumn(
        modifier = Modifier.fillMaxSize(),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        if (pending.isNotEmpty()) {
            item {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        SectionLabel("Waiting on phone (${pending.size})")
                        Text("Syncs automatically once connected to home Wi-Fi", color = UpscalerColors.Weak, fontSize = 12.sp)
                    }
                    OutlinedButton(
                        shape = RoundedCornerShape(10.dp),
                        border = BorderStroke(1.dp, UpscalerColors.Border),
                        onClick = { IngestWorker.enqueue(context) },
                    ) {
                        Text("Sync now", color = UpscalerColors.Text, fontSize = 13.sp)
                    }
                }
            }
            items(pending, key = { "local-${it.id}" }) { item ->
                UpscalerCard {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Box(
                            modifier = Modifier
                                .size(42.dp)
                                .clip(RoundedCornerShape(10.dp))
                                .background(UpscalerColors.Warn.copy(alpha = 0.14f)),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = if (item.isLink) Icons.Default.Link else Icons.Default.PhotoLibrary,
                                contentDescription = null,
                                tint = UpscalerColors.Warn,
                                modifier = Modifier.size(20.dp),
                            )
                        }
                        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Text(item.displayName, color = UpscalerColors.Text, fontWeight = FontWeight.Medium, fontSize = 14.sp, maxLines = 1, overflow = TextOverflow.Ellipsis)
                            val meta = if (item.isLink) "Web link · ${item.mode.label}" else "Staged file · ${Formatters.bytes(item.sizeBytes)} · ${item.mode.label}"
                            Text(meta, color = UpscalerColors.Weak, fontSize = 12.sp)
                            item.lastError?.let {
                                Text(it, color = UpscalerColors.Bad, fontSize = 11.sp, maxLines = 2)
                            }
                        }
                        IconButton(onClick = {
                            scope.launch {
                                MediaStager.deleteStagedFile(item)
                                app.db.dao().deleteById(item.id)
                            }
                        }) {
                            Icon(Icons.Default.Delete, contentDescription = "Remove", tint = UpscalerColors.Weak)
                        }
                    }
                }
            }
        }

        if (pcItems.isEmpty() && pending.isEmpty()) {
            item {
                UpscalerCard {
                    Column(
                        modifier = Modifier.fillMaxWidth().padding(vertical = 12.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(52.dp)
                                .clip(RoundedCornerShape(14.dp))
                                .background(UpscalerColors.Accent.copy(alpha = 0.16f)),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(Icons.Default.CloudUpload, contentDescription = null, tint = UpscalerColors.AccentHi, modifier = Modifier.size(26.dp))
                        }
                        Text("Your queue is clear", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 17.sp)
                        Text(
                            "Share any link from YouTube, X, or Chrome, or share photos and videos from Gallery to \"Send to Upscaler PC\".",
                            color = UpscalerColors.Weak,
                            fontSize = 13.sp,
                        )
                        Spacer(Modifier.height(4.dp))
                        Button(
                            modifier = Modifier.fillMaxWidth().height(44.dp),
                            shape = RoundedCornerShape(12.dp),
                            colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent),
                            onClick = onGoIngest,
                        ) {
                            Text("Add link or pick media", color = Color.White, fontWeight = FontWeight.SemiBold)
                        }
                    }
                }
            }
        } else if (pcItems.isNotEmpty()) {
            item {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    SectionLabel("PC Queue (${pcItems.size})")
                    if (online && pcItems.any { it.state == "ready" }) {
                        Button(
                            shape = RoundedCornerShape(10.dp),
                            colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent),
                            contentPadding = PaddingValues(horizontal = 14.dp, vertical = 6.dp),
                            onClick = { scope.launch { runCatching { app.api.startAll(config) } } },
                        ) {
                            Text("Start all", color = Color.White, fontSize = 13.sp, fontWeight = FontWeight.SemiBold)
                        }
                    }
                }
            }
        }

        items(pcItems, key = { "pc-${it.id}" }) { item ->
            var saving by remember { mutableStateOf(false) }
            val (stateText, stateColor) = prettyState(item.state)
            UpscalerCard {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (item.hasThumbnail) {
                        AsyncImage(
                            model = "${config.baseUrl}/api/v1/items/${item.id}/thumbnail",
                            imageLoader = imageLoader,
                            contentDescription = null,
                            contentScale = ContentScale.Crop,
                            modifier = Modifier
                                .size(width = 76.dp, height = 46.dp)
                                .clip(RoundedCornerShape(8.dp))
                                .background(UpscalerColors.Raised),
                        )
                    } else {
                        Box(
                            modifier = Modifier
                                .size(width = 76.dp, height = 46.dp)
                                .clip(RoundedCornerShape(8.dp))
                                .background(UpscalerColors.Raised),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = if (item.kind == "image") Icons.Default.PhotoLibrary else Icons.Default.Link,
                                contentDescription = null,
                                tint = UpscalerColors.Weak,
                                modifier = Modifier.size(20.dp),
                            )
                        }
                    }
                    Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text(
                                item.name,
                                color = UpscalerColors.Text,
                                fontWeight = FontWeight.SemiBold,
                                fontSize = 14.sp,
                                modifier = Modifier.weight(1f),
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            Spacer(Modifier.width(8.dp))
                            StatusPill(text = stateText, color = stateColor)
                        }
                        if (item.summary.isNotBlank()) {
                            Text(item.summary, color = UpscalerColors.Weak, fontSize = 12.sp, maxLines = 1, overflow = TextOverflow.Ellipsis)
                        }
                    }
                }

                if (item.state == "working" || item.state == "downloading") {
                    val frac = item.fraction
                    if (frac != null) {
                        LinearProgressIndicator(
                            progress = { frac.coerceIn(0f, 1f) },
                            modifier = Modifier.fillMaxWidth().height(6.dp).clip(RoundedCornerShape(3.dp)),
                            color = UpscalerColors.Accent,
                            trackColor = UpscalerColors.Raised,
                        )
                    } else {
                        LinearProgressIndicator(
                            modifier = Modifier.fillMaxWidth().height(6.dp).clip(RoundedCornerShape(3.dp)),
                            color = UpscalerColors.Accent,
                            trackColor = UpscalerColors.Raised,
                        )
                    }
                    val info = buildList {
                        if (item.stage.isNotBlank()) add(item.stage)
                        item.fps?.let { add("${it.toInt()} fps") }
                        item.etaSecs?.let { add("${Formatters.duration(it)} left") }
                    }.joinToString(" · ")
                    if (info.isNotBlank()) Text(info, color = UpscalerColors.Weak, fontSize = 12.sp)
                }

                item.error?.let {
                    Text(it, color = UpscalerColors.Bad, fontSize = 12.sp, maxLines = 3)
                }

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (item.state == "ready") {
                        OutlinedButton(
                            shape = RoundedCornerShape(10.dp),
                            border = BorderStroke(1.dp, UpscalerColors.Border),
                            onClick = { scope.launch { runCatching { app.api.startItem(config, item.id) } } },
                        ) {
                            Icon(Icons.Default.PlayArrow, contentDescription = null, modifier = Modifier.size(16.dp))
                            Text(" Start", fontSize = 13.sp)
                        }
                    }
                    if (item.state == "working" || item.state == "downloading" || item.state == "queued") {
                        OutlinedButton(
                            shape = RoundedCornerShape(10.dp),
                            border = BorderStroke(1.dp, UpscalerColors.Border),
                            onClick = { scope.launch { runCatching { app.api.cancelItem(config, item.id) } } },
                        ) {
                            Icon(Icons.Default.Stop, contentDescription = null, modifier = Modifier.size(16.dp))
                            Text(" Cancel", fontSize = 13.sp)
                        }
                    }
                    if (item.state == "failed" || item.state == "download_failed") {
                        OutlinedButton(
                            shape = RoundedCornerShape(10.dp),
                            border = BorderStroke(1.dp, UpscalerColors.Border),
                            onClick = { scope.launch { runCatching { app.api.retryItem(config, item.id) } } },
                        ) {
                            Icon(Icons.Default.Refresh, contentDescription = null, modifier = Modifier.size(16.dp))
                            Text(" Retry", fontSize = 13.sp)
                        }
                    }
                    if (item.hasOutput) {
                        Button(
                            shape = RoundedCornerShape(10.dp),
                            colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent),
                            enabled = !saving,
                            onClick = {
                                saving = true
                                scope.launch {
                                    val msg = runCatching { GallerySaver.saveItem(context, item) }
                                        .getOrElse { "Save failed: ${it.message}" }
                                    saving = false
                                    Toast.makeText(context, msg, Toast.LENGTH_LONG).show()
                                }
                            }
                        ) {
                            Icon(Icons.Default.Download, contentDescription = null, modifier = Modifier.size(16.dp), tint = Color.White)
                            Text(if (saving) " Saving…" else " Save to Gallery", color = Color.White, fontSize = 13.sp)
                        }
                    }
                    Spacer(Modifier.weight(1f))
                    IconButton(onClick = { scope.launch { runCatching { app.api.removeItem(config, item.id) } } }) {
                        Icon(Icons.Default.Delete, contentDescription = "Delete", tint = UpscalerColors.Weak)
                    }
                }
            }
        }
    }
}

@Composable
private fun IngestTab(app: UpscalerApp, config: ServerConfig, online: Boolean, pendingCount: Int) {
    val context = LocalContext.current
    val clipboard = LocalClipboardManager.current
    val scope = rememberCoroutineScope()
    var urlInput by remember { mutableStateOf("") }
    var mode by remember { mutableStateOf(config.defaultMode) }
    var inspected by remember { mutableStateOf<LinkInfo?>(null) }
    var statusMsg by remember { mutableStateOf<String?>(null) }
    var statusError by remember { mutableStateOf(false) }
    var busy by remember { mutableStateOf(false) }

    val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickMultipleVisualMedia(20)) { uris ->
        if (uris.isEmpty()) return@rememberLauncherForActivityResult
        scope.launch {
            busy = true
            statusError = false
            var count = 0
            for (uri in uris) {
                runCatching {
                    val entity = MediaStager.stageUri(context, uri, mode)
                    app.db.dao().insert(entity)
                    count++
                }
            }
            if (count > 0) IngestWorker.enqueue(context)
            busy = false
            statusMsg = if (online) "Uploading $count file(s) to ${config.pcName}" else "Staged $count file(s) — will sync on home Wi-Fi"
        }
    }

    LazyColumn(
        modifier = Modifier.fillMaxSize(),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        item {
            UpscalerCard {
                SectionLabel("Action on PC")
                SegmentedModeBar(
                    selected = mode,
                    onSelect = {
                        mode = it
                        app.vault.updateDefaultMode(it)
                    },
                )
                Text(mode.blurb, color = UpscalerColors.Weak, fontSize = 12.sp)
            }
        }

        item {
            UpscalerCard {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Icon(Icons.Default.Link, contentDescription = null, tint = UpscalerColors.AccentHi, modifier = Modifier.size(18.dp))
                    Text("Web Link", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 16.sp)
                }
                OutlinedTextField(
                    value = urlInput,
                    onValueChange = { urlInput = it; inspected = null },
                    modifier = Modifier.fillMaxWidth(),
                    shape = RoundedCornerShape(12.dp),
                    colors = OutlinedTextFieldDefaults.colors(
                        focusedBorderColor = UpscalerColors.Accent,
                        unfocusedBorderColor = UpscalerColors.Border,
                        focusedContainerColor = UpscalerColors.Bg,
                        unfocusedContainerColor = UpscalerColors.Bg,
                    ),
                    placeholder = { Text("YouTube, X, Vimeo, or direct media URL", color = UpscalerColors.Weak, fontSize = 13.sp) },
                    trailingIcon = {
                        IconButton(onClick = {
                            val clip = clipboard.getText()?.text.orEmpty()
                            val found = ShareTextParser.extractUrls(clip).firstOrNull()
                            if (found != null) {
                                urlInput = found
                                statusMsg = null
                            } else {
                                statusError = true
                                statusMsg = "No URL found in clipboard"
                            }
                        }) {
                            Icon(Icons.Default.ContentPaste, contentDescription = "Paste", tint = UpscalerColors.AccentHi)
                        }
                    },
                    singleLine = true,
                )

                Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                    OutlinedButton(
                        modifier = Modifier.weight(1f).height(44.dp),
                        shape = RoundedCornerShape(12.dp),
                        border = BorderStroke(1.dp, UpscalerColors.Border),
                        enabled = online && urlInput.isNotBlank() && !busy,
                        onClick = {
                            scope.launch {
                                busy = true
                                statusMsg = null
                                statusError = false
                                val url = ShareTextParser.extractUrls(urlInput).firstOrNull() ?: urlInput.trim()
                                val res = runCatching { app.api.linkInfo(config, url) }
                                inspected = res.getOrNull()
                                res.exceptionOrNull()?.let {
                                    statusError = true
                                    statusMsg = it.message
                                }
                                busy = false
                            }
                        },
                    ) { Text("Inspect", color = UpscalerColors.Text) }

                    Button(
                        modifier = Modifier.weight(2f).height(44.dp),
                        shape = RoundedCornerShape(12.dp),
                        colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent),
                        enabled = urlInput.isNotBlank() && !busy,
                        onClick = {
                            val urls = ShareTextParser.extractUrls(urlInput)
                            if (urls.isEmpty()) {
                                statusError = true
                                statusMsg = "Enter a valid http(s) URL"
                                return@Button
                            }
                            scope.launch {
                                val dao = app.db.dao()
                                for (u in urls) {
                                    if (dao.findByUrl(u) == null) {
                                        dao.insert(
                                            PendingIngestEntity(
                                                kind = PendingIngestEntity.KIND_LINK,
                                                url = u,
                                                displayName = u,
                                                modeWire = mode.wire,
                                            )
                                        )
                                    }
                                }
                                IngestWorker.enqueue(context)
                                urlInput = ""
                                inspected = null
                                statusError = false
                                statusMsg = if (online) "Sent link to ${config.pcName}" else "Queued link for home Wi-Fi"
                            }
                        },
                    ) {
                        Text(
                            if (online) "Send to PC" else "Queue for Wi-Fi",
                            color = Color.White,
                            fontWeight = FontWeight.SemiBold,
                        )
                    }
                }

                inspected?.let { info ->
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(10.dp))
                            .background(UpscalerColors.Raised)
                            .padding(12.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Text(info.title.ifBlank { info.site }, color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 14.sp)
                        val facts = buildList {
                            if (info.width != null && info.height != null) add("${info.width}×${info.height}")
                            info.seconds?.let { add(Formatters.duration(it.toLong())) }
                            info.sizeBytes?.let { add(Formatters.bytes(it)) }
                            info.videoCodec?.let { add(it) }
                        }.joinToString(" · ")
                        if (facts.isNotBlank()) Text(facts, color = UpscalerColors.Weak, fontSize = 12.sp)
                    }
                }
            }
        }

        item {
            UpscalerCard {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Icon(Icons.Default.PhotoLibrary, contentDescription = null, tint = UpscalerColors.AccentHi, modifier = Modifier.size(18.dp))
                        Text("Photos & Videos", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 16.sp)
                    }
                    if (pendingCount > 0) {
                        StatusPill(text = "$pendingCount queued", color = UpscalerColors.Warn)
                    }
                }
                Text(
                    "Pick from your phone's library. Away from home Wi-Fi, originals are staged safely on-device and uploaded automatically when you reconnect.",
                    color = UpscalerColors.Weak,
                    fontSize = 13.sp,
                )
                Button(
                    modifier = Modifier.fillMaxWidth().height(46.dp),
                    shape = RoundedCornerShape(12.dp),
                    colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Raised),
                    border = BorderStroke(1.dp, UpscalerColors.Border),
                    enabled = !busy,
                    onClick = { picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageAndVideo)) },
                ) {
                    Icon(Icons.Default.PhotoLibrary, contentDescription = null, tint = UpscalerColors.AccentHi, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text("Pick Photos or Videos", color = UpscalerColors.Text, fontWeight = FontWeight.Medium)
                }
            }
        }

        statusMsg?.let { msg ->
            item {
                StatusPill(
                    text = msg,
                    color = if (statusError) UpscalerColors.Bad else UpscalerColors.Good,
                )
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun PcTab(
    app: UpscalerApp,
    config: ServerConfig,
    health: PcHealth?,
    online: Boolean,
    discovered: List<com.upscaler.companion.data.DiscoveredPc>,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var host by remember(config.host) { mutableStateOf(config.host) }
    var port by remember(config.port) { mutableStateOf(config.port.toString()) }
    var token by remember(config.token) { mutableStateOf(config.token) }
    var showToken by remember { mutableStateOf(false) }
    var showManual by remember(config.isPaired) { mutableStateOf(!config.isPaired) }
    var note by remember { mutableStateOf<String?>(null) }

    val qrLauncher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { res ->
        val raw = res.data?.getStringExtra(PairActivity.EXTRA_PAIR_URI) ?: return@rememberLauncherForActivityResult
        val parsed = PairingUri.parse(raw)
        if (parsed != null) {
            app.vault.save(
                ServerConfig(
                    host = parsed.host,
                    port = parsed.port,
                    token = parsed.token,
                    pcName = parsed.name,
                    defaultMode = config.defaultMode,
                )
            )
            IngestWorker.enqueue(context)
            note = "Paired with ${parsed.name} (${parsed.host}:${parsed.port})"
        } else {
            note = "Invalid or non-LAN pairing QR code"
        }
    }

    LazyColumn(
        modifier = Modifier.fillMaxSize(),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            UpscalerCard {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(
                            health?.hostName ?: config.pcName,
                            color = UpscalerColors.Text,
                            fontWeight = FontWeight.SemiBold,
                            fontSize = 18.sp,
                        )
                        if (config.isPaired) {
                            Text("${config.host}:${config.port}", color = UpscalerColors.Weak, fontSize = 12.sp)
                        }
                    }
                    StatusPill(
                        text = if (online) "Online" else "Offline",
                        color = if (online) UpscalerColors.Good else UpscalerColors.Weak,
                        dot = true,
                    )
                }

                if (health != null) {
                    Text(health.gpu, color = UpscalerColors.Text, fontSize = 13.sp)
                    FlowRow(
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        health.aiEngine?.let { StatusPill(text = it, color = UpscalerColors.AccentHi) }
                        if (health.ytdlpReady) StatusPill(text = "yt-dlp", color = UpscalerColors.Good)
                        if (health.denoReady) StatusPill(text = "Deno", color = UpscalerColors.Good)
                        if (health.comfyReady) StatusPill(text = "ComfyUI", color = UpscalerColors.Good)
                        health.freeDownloadBytes?.let { StatusPill(text = "${Formatters.bytes(it)} free", color = UpscalerColors.Text) }
                    }
                } else {
                    Text(
                        "Open Upscaler on your Windows PC (or run upscaler-daemon) and scan its Phone Companion QR code.",
                        color = UpscalerColors.Weak,
                        fontSize = 13.sp,
                    )
                }

                Spacer(Modifier.height(2.dp))
                Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                    Button(
                        modifier = Modifier.weight(1f).height(44.dp),
                        shape = RoundedCornerShape(12.dp),
                        colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent),
                        onClick = { qrLauncher.launch(Intent(context, PairActivity::class.java)) },
                    ) {
                        Icon(Icons.Default.QrCodeScanner, contentDescription = null, modifier = Modifier.size(18.dp), tint = Color.White)
                        Spacer(Modifier.width(6.dp))
                        Text("Scan QR", color = Color.White, fontWeight = FontWeight.SemiBold)
                    }
                    if (online) {
                        OutlinedButton(
                            modifier = Modifier.weight(1f).height(44.dp),
                            shape = RoundedCornerShape(12.dp),
                            border = BorderStroke(1.dp, UpscalerColors.Border),
                            onClick = {
                                scope.launch {
                                    note = runCatching { app.api.updateYtdlp(config) }.getOrElse { it.message }
                                }
                            },
                        ) { Text("Update yt-dlp", color = UpscalerColors.Text) }
                    }
                }
            }
        }

        if (discovered.isNotEmpty()) {
            item {
                UpscalerCard {
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Icon(Icons.Default.Wifi, contentDescription = null, tint = UpscalerColors.Good, modifier = Modifier.size(18.dp))
                        Text("Found on Wi-Fi", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 15.sp)
                    }
                    discovered.forEach { pc ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(RoundedCornerShape(10.dp))
                                .background(UpscalerColors.Raised)
                                .padding(horizontal = 12.dp, vertical = 8.dp),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column {
                                Text(pc.name, color = UpscalerColors.Text, fontWeight = FontWeight.Medium, fontSize = 14.sp)
                                Text("${pc.host}:${pc.port}", color = UpscalerColors.Weak, fontSize = 12.sp)
                            }
                            OutlinedButton(
                                shape = RoundedCornerShape(10.dp),
                                border = BorderStroke(1.dp, UpscalerColors.Border),
                                onClick = {
                                    host = pc.host
                                    port = pc.port.toString()
                                    if (config.token.isNotEmpty()) {
                                        app.vault.save(config.copy(host = pc.host, port = pc.port, pcName = pc.name))
                                    }
                                },
                            ) { Text("Use IP", color = UpscalerColors.Text, fontSize = 13.sp) }
                        }
                    }
                }
            }
        }

        item {
            UpscalerCard {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clickable { showManual = !showManual },
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column {
                        Text("Manual LAN Settings", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 15.sp)
                        Text(
                            if (showManual) "Private Wi-Fi LAN IPs only (RFC-1918)" else "Tap to edit IP, port, or token",
                            color = UpscalerColors.Weak,
                            fontSize = 12.sp,
                        )
                    }
                    Icon(
                        imageVector = if (showManual) Icons.Default.ExpandLess else Icons.Default.ExpandMore,
                        contentDescription = null,
                        tint = UpscalerColors.Weak,
                    )
                }

                AnimatedVisibility(visible = showManual) {
                    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        val fieldColors = OutlinedTextFieldDefaults.colors(
                            focusedBorderColor = UpscalerColors.Accent,
                            unfocusedBorderColor = UpscalerColors.Border,
                            focusedContainerColor = UpscalerColors.Bg,
                            unfocusedContainerColor = UpscalerColors.Bg,
                        )
                        OutlinedTextField(
                            value = host,
                            onValueChange = { host = it },
                            label = { Text("PC LAN IP (e.g. 192.168.1.42)") },
                            singleLine = true,
                            shape = RoundedCornerShape(12.dp),
                            colors = fieldColors,
                            modifier = Modifier.fillMaxWidth(),
                        )
                        OutlinedTextField(
                            value = port,
                            onValueChange = { port = it },
                            label = { Text("Port") },
                            singleLine = true,
                            shape = RoundedCornerShape(12.dp),
                            colors = fieldColors,
                            modifier = Modifier.fillMaxWidth(),
                        )
                        OutlinedTextField(
                            value = token,
                            onValueChange = { token = it },
                            label = { Text("Pairing Token") },
                            singleLine = true,
                            shape = RoundedCornerShape(12.dp),
                            colors = fieldColors,
                            visualTransformation = if (showToken) VisualTransformation.None else PasswordVisualTransformation(),
                            trailingIcon = {
                                IconButton(onClick = { showToken = !showToken }) {
                                    Icon(
                                        imageVector = if (showToken) Icons.Default.VisibilityOff else Icons.Default.Visibility,
                                        contentDescription = "Toggle token visibility",
                                        tint = UpscalerColors.Weak,
                                    )
                                }
                            },
                            modifier = Modifier.fillMaxWidth(),
                        )
                        Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                            Button(
                                modifier = Modifier.weight(1f).height(44.dp),
                                shape = RoundedCornerShape(12.dp),
                                colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent),
                                onClick = {
                                    val p = port.toIntOrNull() ?: 7865
                                    if (!LanGuard.isPrivateLanHost(host)) {
                                        note = "Only private Wi-Fi LAN IPs (192.168.x.x / 10.x.x.x / 172.16-31.x.x) are allowed."
                                        return@Button
                                    }
                                    app.vault.save(config.copy(host = host.trim(), port = p, token = token.trim()))
                                    IngestWorker.enqueue(context)
                                    note = "Saved LAN settings"
                                    showManual = false
                                },
                            ) { Text("Save", color = Color.White, fontWeight = FontWeight.SemiBold) }
                            if (config.isPaired) {
                                OutlinedButton(
                                    modifier = Modifier.weight(1f).height(44.dp),
                                    shape = RoundedCornerShape(12.dp),
                                    border = BorderStroke(1.dp, UpscalerColors.Bad.copy(alpha = 0.5f)),
                                    onClick = {
                                        app.vault.clearPairing()
                                        note = "Unpaired"
                                    },
                                ) { Text("Unpair", color = UpscalerColors.Bad) }
                            }
                        }
                    }
                }
            }
        }

        note?.let {
            item { StatusPill(text = it, color = UpscalerColors.AccentHi) }
        }
    }
}
