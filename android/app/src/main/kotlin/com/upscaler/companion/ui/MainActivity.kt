package com.upscaler.companion.ui

import android.content.Intent
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.List
import androidx.compose.material.icons.filled.CloudUpload
import androidx.compose.material.icons.filled.Computer
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Download
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Stop
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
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

    // Discover Upscaler PCs on Wi-Fi LAN and auto-heal DHCP IP changes for a paired PC.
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

    // Maintain live SSE stream + initial health check whenever paired config changes.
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
                            kotlinx.coroutines.delay(4000)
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

    Scaffold(
        containerColor = UpscalerColors.Bg,
        topBar = {
            TopAppBar(
                colors = TopAppBarDefaults.topAppBarColors(containerColor = UpscalerColors.Sidebar),
                title = {
                    Column {
                        Text("Upscaler Companion", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 17.sp)
                        val sub = when {
                            !config.isPaired -> "Tap PC tab to scan QR and pair"
                            isOnline -> "${health?.hostName ?: config.pcName} · Connected on Wi-Fi"
                            else -> "${config.pcName} · Offline (queues locally until Wi-Fi)"
                        }
                        Text(sub, color = if (isOnline) UpscalerColors.Good else UpscalerColors.Weak, fontSize = 12.sp)
                    }
                },
                actions = {
                    IconButton(onClick = {
                        scope.launch {
                            health = runCatching { app.api.health(config) }.getOrNull()
                            pcItems = runCatching { app.api.items(config) }.getOrDefault(pcItems)
                            if (pending.isNotEmpty()) IngestWorker.enqueue(context)
                        }
                    }) {
                        Icon(Icons.Default.Refresh, contentDescription = "Refresh", tint = UpscalerColors.Text)
                    }
                }
            )
        },
        bottomBar = {
            NavigationBar(containerColor = UpscalerColors.Sidebar) {
                NavigationBarItem(
                    selected = tab == 0,
                    onClick = { tab = 0 },
                    icon = { Icon(Icons.AutoMirrored.Filled.List, contentDescription = null) },
                    label = { Text("Queue (${pending.size + pcItems.size})") },
                )
                NavigationBarItem(
                    selected = tab == 1,
                    onClick = { tab = 1 },
                    icon = { Icon(Icons.Default.CloudUpload, contentDescription = null) },
                    label = { Text("Ingest") },
                )
                NavigationBarItem(
                    selected = tab == 2,
                    onClick = { tab = 2 },
                    icon = { Icon(Icons.Default.Computer, contentDescription = null) },
                    label = { Text("PC") },
                )
            }
        }
    ) { pad ->
        Box(modifier = Modifier.fillMaxSize().padding(pad)) {
            when (tab) {
                0 -> QueueTab(app, config, pending, pcItems, isOnline)
                1 -> IngestTab(app, config, isOnline)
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
                    Column {
                        Text("Waiting on Phone (${pending.size})", color = UpscalerColors.Warn, fontWeight = FontWeight.SemiBold, fontSize = 14.sp)
                        Text("Syncs automatically once connected to home Wi-Fi", color = UpscalerColors.Weak, fontSize = 12.sp)
                    }
                    OutlinedButton(onClick = { IngestWorker.enqueue(context) }) {
                        Text("Sync now")
                    }
                }
            }
            items(pending, key = { "local-${it.id}" }) { item ->
                Card(colors = CardDefaults.cardColors(containerColor = UpscalerColors.Surface)) {
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(14.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(item.displayName, color = UpscalerColors.Text, fontWeight = FontWeight.Medium, maxLines = 1, overflow = TextOverflow.Ellipsis)
                            val meta = buildString {
                                append(if (item.isLink) "URL link" else "Local file · ${Formatters.bytes(item.sizeBytes)}")
                                append(" · ${item.mode.label}")
                            }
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

        item {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text("PC Queue (${pcItems.size})", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 15.sp)
                if (online && pcItems.any { it.state == "ready" }) {
                    Button(onClick = { scope.launch { runCatching { app.api.startAll(config) } } }) {
                        Text("Start all")
                    }
                }
            }
        }

        if (pcItems.isEmpty() && pending.isEmpty()) {
            item {
                Card(colors = CardDefaults.cardColors(containerColor = UpscalerColors.Surface)) {
                    Column(modifier = Modifier.fillMaxWidth().padding(20.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text("Queue is empty", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold)
                        Text(
                            "Share any link from YouTube, X, or Chrome, or share photos/videos from your Gallery to \"Send to Upscaler PC\".",
                            color = UpscalerColors.Weak,
                            fontSize = 13.sp,
                        )
                    }
                }
            }
        }

        items(pcItems, key = { "pc-${it.id}" }) { item ->
            var saving by remember { mutableStateOf(false) }
            Card(colors = CardDefaults.cardColors(containerColor = UpscalerColors.Surface)) {
                Column(modifier = Modifier.fillMaxWidth().padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.CenterVertically) {
                        Text(item.name, color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, modifier = Modifier.weight(1f), maxLines = 1, overflow = TextOverflow.Ellipsis)
                        val color = when (item.state) {
                            "done" -> UpscalerColors.Good
                            "working", "downloading" -> UpscalerColors.AccentHi
                            "failed", "download_failed", "unusable" -> UpscalerColors.Bad
                            else -> UpscalerColors.Weak
                        }
                        Text(item.state.replace('_', ' '), color = color, fontSize = 12.sp, fontWeight = FontWeight.Medium)
                    }
                    if (item.summary.isNotBlank()) {
                        Text(item.summary, color = UpscalerColors.Weak, fontSize = 12.sp)
                    }
                    if (item.state == "working" || item.state == "downloading") {
                        val frac = item.fraction
                        if (frac != null) {
                            LinearProgressIndicator(progress = { frac.coerceIn(0f, 1f) }, modifier = Modifier.fillMaxWidth())
                        } else {
                            LinearProgressIndicator(modifier = Modifier.fillMaxWidth())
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
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        if (item.state == "ready") {
                            OutlinedButton(onClick = { scope.launch { runCatching { app.api.startItem(config, item.id) } } }) {
                                Icon(Icons.Default.PlayArrow, contentDescription = null, modifier = Modifier.size(16.dp))
                                Text(" Start")
                            }
                        }
                        if (item.state == "working" || item.state == "downloading" || item.state == "queued") {
                            OutlinedButton(onClick = { scope.launch { runCatching { app.api.cancelItem(config, item.id) } } }) {
                                Icon(Icons.Default.Stop, contentDescription = null, modifier = Modifier.size(16.dp))
                                Text(" Cancel")
                            }
                        }
                        if (item.state == "failed" || item.state == "download_failed") {
                            OutlinedButton(onClick = { scope.launch { runCatching { app.api.retryItem(config, item.id) } } }) {
                                Icon(Icons.Default.Refresh, contentDescription = null, modifier = Modifier.size(16.dp))
                                Text(" Retry")
                            }
                        }
                        if (item.hasOutput) {
                            Button(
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
                                Icon(Icons.Default.Download, contentDescription = null, modifier = Modifier.size(16.dp))
                                Text(if (saving) " Saving…" else " Save to Phone")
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
}

@Composable
private fun IngestTab(app: UpscalerApp, config: ServerConfig, online: Boolean) {
    val context = LocalContext.current
    val clipboard = LocalClipboardManager.current
    val scope = rememberCoroutineScope()
    var urlInput by remember { mutableStateOf("") }
    var mode by remember { mutableStateOf(config.defaultMode) }
    var inspected by remember { mutableStateOf<LinkInfo?>(null) }
    var statusMsg by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }

    val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickMultipleVisualMedia(20)) { uris ->
        if (uris.isEmpty()) return@rememberLauncherForActivityResult
        scope.launch {
            busy = true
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
            Card(colors = CardDefaults.cardColors(containerColor = UpscalerColors.Surface)) {
                Column(modifier = Modifier.fillMaxWidth().padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Text("Ingest from Web Link", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 16.sp)
                    OutlinedTextField(
                        value = urlInput,
                        onValueChange = { urlInput = it; inspected = null },
                        modifier = Modifier.fillMaxWidth(),
                        placeholder = { Text("https://youtube.com/... or direct video/photo URL") },
                        singleLine = true,
                    )
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        OutlinedButton(onClick = {
                            val clip = clipboard.getText()?.text.orEmpty()
                            val found = ShareTextParser.extractUrls(clip).firstOrNull()
                            if (found != null) urlInput = found
                            else statusMsg = "No URL found in clipboard"
                        }) { Text("Paste") }

                        OutlinedButton(
                            enabled = online && urlInput.isNotBlank() && !busy,
                            onClick = {
                                scope.launch {
                                    busy = true
                                    statusMsg = null
                                    val url = ShareTextParser.extractUrls(urlInput).firstOrNull() ?: urlInput.trim()
                                    val res = runCatching { app.api.linkInfo(config, url) }
                                    inspected = res.getOrNull()
                                    res.exceptionOrNull()?.let { statusMsg = it.message }
                                    busy = false
                                }
                            }
                        ) { Text("Inspect") }

                        Button(
                            enabled = urlInput.isNotBlank() && !busy,
                            onClick = {
                                val urls = ShareTextParser.extractUrls(urlInput)
                                if (urls.isEmpty()) {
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
                                    statusMsg = if (online) "Sent link to ${config.pcName}" else "Queued link for home Wi-Fi"
                                }
                            }
                        ) { Text(if (online) "Send" else "Queue") }
                    }

                    inspected?.let { info ->
                        Column(
                            modifier = Modifier.fillMaxWidth().background(UpscalerColors.Raised, RoundedCornerShape(8.dp)).padding(10.dp),
                            verticalArrangement = Arrangement.spacedBy(3.dp),
                        ) {
                            Text(info.title.ifBlank { info.site }, color = UpscalerColors.Text, fontWeight = FontWeight.Medium)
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
        }

        item {
            Card(colors = CardDefaults.cardColors(containerColor = UpscalerColors.Surface)) {
                Column(modifier = Modifier.fillMaxWidth().padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Text("Ingest Local Photos & Videos", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 16.sp)
                    Text("Pick images or videos from your phone. If you're away from home, they are staged locally and uploaded automatically on Wi-Fi.", color = UpscalerColors.Weak, fontSize = 13.sp)
                    Button(
                        enabled = !busy,
                        onClick = { picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageAndVideo)) }
                    ) {
                        Text("Pick Photos or Videos")
                    }
                }
            }
        }

        item {
            Card(colors = CardDefaults.cardColors(containerColor = UpscalerColors.Surface)) {
                Column(modifier = Modifier.fillMaxWidth().padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("Default Mode on PC", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 15.sp)
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        IngestMode.entries.forEach { m ->
                            FilterChip(
                                selected = mode == m,
                                onClick = {
                                    mode = m
                                    app.vault.updateDefaultMode(m)
                                },
                                label = { Text(m.label) }
                            )
                        }
                    }
                    Text(mode.blurb, color = UpscalerColors.Weak, fontSize = 12.sp)
                }
            }
        }

        statusMsg?.let { msg ->
            item {
                Text(msg, color = UpscalerColors.Good, fontSize = 13.sp, modifier = Modifier.padding(horizontal = 4.dp))
            }
        }
    }
}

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
            Card(colors = CardDefaults.cardColors(containerColor = UpscalerColors.Surface)) {
                Column(modifier = Modifier.fillMaxWidth().padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.CenterVertically) {
                        Text(health?.hostName ?: config.pcName, color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold, fontSize = 17.sp)
                        Text(
                            if (online) "Online" else "Offline",
                            color = if (online) UpscalerColors.Good else UpscalerColors.Weak,
                            fontWeight = FontWeight.SemiBold,
                        )
                    }
                    if (health != null) {
                        Text(health.gpu, color = UpscalerColors.Text, fontSize = 13.sp)
                        health.aiEngine?.let { Text("AI: $it", color = UpscalerColors.Weak, fontSize = 12.sp) }
                        val extras = buildList {
                            if (health.ytdlpReady) add("yt-dlp ready")
                            if (health.denoReady) add("Deno ready")
                            if (health.comfyReady) add("ComfyUI ready")
                            health.freeDownloadBytes?.let { add("${Formatters.bytes(it)} free") }
                        }.joinToString(" · ")
                        if (extras.isNotBlank()) Text(extras, color = UpscalerColors.Weak, fontSize = 12.sp)
                    } else {
                        Text("Open Upscaler on your Windows PC (or run upscaler-daemon) and scan the QR code.", color = UpscalerColors.Weak, fontSize = 13.sp)
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Button(onClick = { qrLauncher.launch(Intent(context, PairActivity::class.java)) }) {
                            Icon(Icons.Default.QrCodeScanner, contentDescription = null, modifier = Modifier.size(18.dp))
                            Text(" Scan Pairing QR")
                        }
                        if (online) {
                            OutlinedButton(onClick = {
                                scope.launch {
                                    note = runCatching { app.api.updateYtdlp(config) }.getOrElse { it.message }
                                }
                            }) { Text("Update yt-dlp") }
                        }
                    }
                }
            }
        }

        if (discovered.isNotEmpty()) {
            item {
                Card(colors = CardDefaults.cardColors(containerColor = UpscalerColors.Surface)) {
                    Column(modifier = Modifier.fillMaxWidth().padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text("Found on Wi-Fi (mDNS)", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold)
                        discovered.forEach { pc ->
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text("${pc.name} (${pc.host}:${pc.port})", color = UpscalerColors.Weak, fontSize = 13.sp)
                                OutlinedButton(onClick = {
                                    host = pc.host
                                    port = pc.port.toString()
                                    if (config.token.isNotEmpty()) {
                                        app.vault.save(config.copy(host = pc.host, port = pc.port, pcName = pc.name))
                                    }
                                }) { Text("Use IP") }
                            }
                        }
                    }
                }
            }
        }

        item {
            Card(colors = CardDefaults.cardColors(containerColor = UpscalerColors.Surface)) {
                Column(modifier = Modifier.fillMaxWidth().padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text("Manual LAN Settings", color = UpscalerColors.Text, fontWeight = FontWeight.SemiBold)
                    OutlinedTextField(value = host, onValueChange = { host = it }, label = { Text("PC LAN IP (e.g. 192.168.1.42)") }, singleLine = true, modifier = Modifier.fillMaxWidth())
                    OutlinedTextField(value = port, onValueChange = { port = it }, label = { Text("Port") }, singleLine = true, modifier = Modifier.fillMaxWidth())
                    OutlinedTextField(value = token, onValueChange = { token = it }, label = { Text("Pairing Token") }, singleLine = true, modifier = Modifier.fillMaxWidth())
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Button(onClick = {
                            val p = port.toIntOrNull() ?: 7865
                            if (!LanGuard.isPrivateLanHost(host)) {
                                note = "Only private Wi-Fi LAN IPs (192.168.x.x / 10.x.x.x / 172.16-31.x.x) are allowed."
                                return@Button
                            }
                            app.vault.save(config.copy(host = host.trim(), port = p, token = token.trim()))
                            IngestWorker.enqueue(context)
                            note = "Saved LAN settings"
                        }) { Text("Save") }
                        if (config.isPaired) {
                            OutlinedButton(onClick = {
                                app.vault.clearPairing()
                                note = "Unpaired"
                            }) { Text("Unpair") }
                        }
                    }
                }
            }
        }

        note?.let {
            item { Text(it, color = UpscalerColors.AccentHi, fontSize = 13.sp) }
        }
    }
}
