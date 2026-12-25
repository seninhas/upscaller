package com.upscaler.companion.ui

import android.Manifest
import android.content.Intent
import android.os.Build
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
import androidx.compose.foundation.border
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
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.ExpandLess
import androidx.compose.material.icons.filled.ExpandMore
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.PhotoLibrary
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material.icons.filled.Visibility
import androidx.compose.material.icons.filled.VisibilityOff
import androidx.compose.material.icons.filled.Wifi
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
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
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import coil.compose.AsyncImage
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.bubble.BubbleService
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.DiscoveredPc
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.LinkInfo
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PairingUri
import com.upscaler.companion.data.PcHealth
import com.upscaler.companion.data.PcQueueItem
import com.upscaler.companion.data.PendingIngestEntity
import com.upscaler.companion.data.ReconnectPause
import com.upscaler.companion.data.SentItemEntity
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.ShareTextParser
import com.upscaler.companion.work.GallerySaver
import com.upscaler.companion.work.IngestWorker
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

class MainActivity : ComponentActivity() {
    /** From a link that opened the app. Any web page can hold one, so it needs the user's OK. */
    private var askToPair by mutableStateOf<PairingUri?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        handlePairingIntent(intent)
        setContent {
            UpscalerTheme {
                CompanionCommandDeck(app = application as UpscalerApp)
                askToPair?.let { pc ->
                    PairDialog(pc, onPair = { answered(); pair(pc) }, onDismiss = { answered() })
                }
            }
        }
    }

    override fun onStart() {
        super.onStart()
        BubbleService.startIfEnabled(this)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handlePairingIntent(intent)
    }

    private fun handlePairingIntent(intent: Intent?) {
        val data = intent?.dataString ?: return
        askToPair = PairingUri.parse(data) ?: return
    }

    /** The link stays until then, so that the question survives the screen turning. */
    private fun answered() {
        askToPair = null
        setIntent(Intent(this, MainActivity::class.java))
    }

    private fun pair(parsed: PairingUri) {
        val app = application as UpscalerApp
        app.pairWith(
            ServerConfig(
                host = parsed.host,
                port = parsed.port,
                token = parsed.token,
                pcName = parsed.name,
                defaultMode = app.vault.current().defaultMode,
            )
        )
        Toast.makeText(this, "Paired with ${parsed.name}", Toast.LENGTH_SHORT).show()
    }
}

@Composable
private fun PairDialog(pc: PairingUri, onPair: () -> Unit, onDismiss: () -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = UpscalerColors.Panel,
        titleContentColor = UpscalerColors.Text,
        textContentColor = UpscalerColors.Weak,
        title = { Text(stringResource(R.string.pair_ask_title, pc.name)) },
        text = { Text(stringResource(R.string.pair_ask_text, "${pc.host}:${pc.port}")) },
        confirmButton = {
            TextButton(onClick = onPair) { Text(stringResource(R.string.pair_ask_yes), color = UpscalerColors.Accent) }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text(stringResource(R.string.pair_ask_no), color = UpscalerColors.Text) }
        },
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun CompanionCommandDeck(app: UpscalerApp) {
    val context = LocalContext.current
    val clipboard = LocalClipboardManager.current
    val scope = rememberCoroutineScope()
    val config by app.vault.config.collectAsState()
    val pending by app.db.dao().observeAll().collectAsState(initial = emptyList())
    val discovered by app.discovery.found.collectAsState()
    val withGallery = rememberGalleryAccess()
    val features by app.prefs.features.collectAsState()
    var choosing by remember { mutableStateOf<String?>(null) }
    var pictures by remember { mutableStateOf(false) }

    // Once, and only when there is a PC whose news they would be about.
    val askNotifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {}
    LaunchedEffect(config.isPaired) {
        if (config.isPaired && !app.prefs.askedNotifications && Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            app.prefs.askedNotifications = true
            askNotifications.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    /** Started or tried again by hand: this phone's items are followed from then on. */
    fun followAgain(item: PcQueueItem) {
        val key = item.key ?: return
        if (item.phone == app.prefs.phoneTag) scope.launch { app.follow(listOf(SentItemEntity(key, item.name))) }
    }

    var pcItems by remember { mutableStateOf<List<PcQueueItem>>(emptyList()) }
    var health by remember { mutableStateOf<PcHealth?>(null) }
    var sseConnected by remember { mutableStateOf(false) }
    val reconnect = remember { Channel<Unit>(Channel.CONFLATED) }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val isOnline = sseConnected || health != null
    val imageLoader = remember(config.token) { rememberAuthedImageLoader(context, config) }

    // Quick-Ingest strip state
    var urlInput by remember { mutableStateOf("") }
    var mode by remember(config.defaultMode) { mutableStateOf(config.defaultMode) }
    var inspected by remember { mutableStateOf<LinkInfo?>(null) }
    var inspecting by remember { mutableStateOf(false) }
    var ingestBusy by remember { mutableStateOf(false) }
    var ingestError by remember { mutableStateOf<String?>(null) }

    // PC Telemetry & Pairing sheet state
    var showPcSheet by remember { mutableStateOf(false) }
    var openSheetManualExpanded by remember { mutableStateOf(false) }
    var sheetNote by remember { mutableStateOf<String?>(null) }

    val qrLauncher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { res ->
        val raw = res.data?.getStringExtra(PairActivity.EXTRA_PAIR_URI) ?: return@rememberLauncherForActivityResult
        val parsed = PairingUri.parse(raw)
        if (parsed != null) {
            app.pairWith(
                ServerConfig(
                    host = parsed.host,
                    port = parsed.port,
                    token = parsed.token,
                    pcName = parsed.name,
                    defaultMode = config.defaultMode,
                )
            )
            sheetNote = "PAIRED · ${parsed.name} (${parsed.host}:${parsed.port})"
            Toast.makeText(context, "Paired with ${parsed.name}", Toast.LENGTH_SHORT).show()
        } else {
            sheetNote = "INVALID OR NON-LAN QR CODE"
            Toast.makeText(context, "Invalid or non-LAN QR code", Toast.LENGTH_SHORT).show()
        }
    }

    val mediaPicker = rememberLauncherForActivityResult(ActivityResultContracts.PickMultipleVisualMedia(20)) { uris ->
        if (uris.isEmpty()) return@rememberLauncherForActivityResult
        scope.launch {
            ingestBusy = true
            ingestError = null
            var count = 0
            for (uri in uris) {
                runCatching {
                    val entity = MediaStager.stageUri(context, uri, mode, app.prefs.wishFor(mode))
                    app.db.dao().insert(entity)
                    count++
                }
            }
            if (count > 0) IngestWorker.enqueue(context, IngestWorker.Kind.FILES, byUser = true)
            ingestBusy = false
            val msg = if (isOnline) "Uploading $count file(s) to ${config.pcName}" else "Staged $count file(s) offline"
            Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
        }
    }

    LaunchedEffect(config.pcName, config.isPaired) {
        // Only while the screen is visible, as looking around the network costs battery.
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            app.discovery.start { pc ->
                val cur = app.vault.current()
                if (cur.isPaired && (cur.host != pc.host || cur.port != pc.port)) {
                    scope.launch {
                        // Only if the PC at the old address is gone: it may have more than one.
                        if (!app.api.ping(cur) && app.finder.follow(pc)) IngestWorker.enqueue(context)
                    }
                }
            }
            try {
                awaitCancellation()
            } finally {
                app.discovery.stop()
            }
        }
    }

    LaunchedEffect(config.host, config.port, config.token) {
        if (!config.isPaired || !LanGuard.isPrivateLanHost(config.host)) {
            health = null
            pcItems = emptyList()
            return@LaunchedEffect
        }
        // Only while the screen is visible. Coming back to it connects at once.
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            val pause = ReconnectPause()
            while (true) {
                launch {
                    health = runCatching { app.health(config) }.getOrNull()
                    if (health != null && pending.isNotEmpty()) {
                        IngestWorker.enqueue(context)
                    }
                }
                val lost = CompletableDeferred<Unit>()
                // A connection that was given up has nothing to say any more.
                fun news(change: () -> Unit) {
                    if (!lost.isCompleted) change()
                }
                val source = app.api.subscribeEvents(
                    cfg = config,
                    onSnapshot = { items -> news { pcItems = items } },
                    onUpdated = { updated ->
                        news {
                            pcItems = if (pcItems.any { it.id == updated.id }) {
                                pcItems.map { if (it.id == updated.id) updated else it }
                            } else {
                                pcItems + updated
                            }
                        }
                    },
                    onRemoved = { id -> news { pcItems = pcItems.filterNot { it.id == id } } },
                    onStateChanged = { connected ->
                        if (connected) {
                            news { sseConnected = true }
                            pause.reset()
                        } else {
                            lost.complete(Unit)
                        }
                    },
                )
                try {
                    lost.await()
                } finally {
                    lost.complete(Unit)
                    source?.cancel()
                    sseConnected = false
                }
                withTimeoutOrNull(pause.next()) { reconnect.receive() }
            }
        }
    }

    fun sendLinks(urls: List<String>) {
        scope.launch {
            ingestBusy = true
            ingestError = null
            app.queueLinks(urls, mode)
            urlInput = ""
            inspected = null
            ingestBusy = false
            val msg = if (isOnline) "Sent link to ${config.pcName}" else "Staged link offline"
            Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
        }
    }

    fun submitUrl() {
        val urls = ShareTextParser.extractUrls(urlInput)
        if (urls.isEmpty()) {
            ingestError = "ENTER VALID HTTP(S) URL"
            return
        }
        if (isOnline && canChoose(urls, features)) {
            pictures = false
            choosing = urls.first()
            return
        }
        if (!isOnline) return sendLinks(urls)
        scope.launch {
            ingestBusy = true
            if (app.isGallery(urls)) {
                pictures = true
                choosing = urls.first()
                ingestBusy = false
            } else {
                sendLinks(urls)
            }
        }
    }

    fun probeUrl() {
        if (!isOnline || urlInput.isBlank() || inspecting || ingestBusy) return
        scope.launch {
            inspecting = true
            ingestError = null
            val url = ShareTextParser.extractUrls(urlInput).firstOrNull() ?: urlInput.trim()
            val res = runCatching { app.api.linkInfo(config, url) }
            inspected = res.getOrNull()
            res.exceptionOrNull()?.let {
                ingestError = it.message?.uppercase() ?: "LINK PROBE FAILED"
            }
            inspecting = false
        }
    }

    choosing?.let {
        PlaylistDialog(app, it, mode, onClose = { choosing = null }, onDone = {
            choosing = null
            urlInput = ""
            inspected = null
        }, pictures = pictures)
    }

    Scaffold(
        containerColor = UpscalerColors.Bg,
        topBar = {
            CommandDeckTopBar(
                subtitle = if (config.isPaired) (health?.hostName ?: config.pcName).uppercase() else "UNPAIRED",
                online = isOnline,
                onOpenLibrary = if (config.isPaired && AppPrefs.LIBRARY in features) {
                    { context.startActivity(Intent(context, LibraryActivity::class.java)) }
                } else {
                    null
                },
                onOpenPcSheet = {
                    openSheetManualExpanded = !config.isPaired
                    showPcSheet = true
                },
                onRefresh = {
                    reconnect.trySend(Unit)
                    scope.launch {
                        if (config.isPaired) {
                            health = runCatching { app.health(config) }.getOrNull()
                            pcItems = runCatching { app.api.items(config) }.getOrDefault(pcItems)
                            if (pending.isNotEmpty()) IngestWorker.enqueue(context)
                        } else {
                            Toast.makeText(context, "Pair with PC first", Toast.LENGTH_SHORT).show()
                        }
                    }
                },
            )
        },
    ) { pad ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(pad),
        ) {
            // Pinned Quick-Ingest Command Strip
            QuickIngestCommandStrip(
                app = app,
                urlInput = urlInput,
                onUrlChange = {
                    urlInput = it
                    inspected = null
                    ingestError = null
                },
                mode = mode,
                onModeSelect = {
                    mode = it
                    app.vault.updateDefaultMode(it)
                },
                online = isOnline,
                busy = ingestBusy,
                inspecting = inspecting,
                inspected = inspected,
                error = ingestError,
                onDismissInfo = { inspected = null },
                onDismissError = { ingestError = null },
                onPaste = {
                    val clip = clipboard.getText()?.text.orEmpty()
                    val found = ShareTextParser.extractUrls(clip).firstOrNull()
                    if (found != null) {
                        urlInput = found
                        inspected = null
                        ingestError = null
                    } else {
                        ingestError = "NO URL IN CLIPBOARD"
                    }
                },
                onPickMedia = {
                    mediaPicker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageAndVideo))
                },
                onInspect = ::probeUrl,
                onSend = ::submitUrl,
                onCreate = if (config.isPaired && AppPrefs.MAKE in features) {
                    { context.startActivity(Intent(context, CreateActivity::class.java)) }
                } else {
                    null
                },
            )

            // Main Scrollable Live Queue
            LazyColumn(
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f),
                contentPadding = PaddingValues(12.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                // Compact telemetry header row
                item(key = "queue-telemetry-header") {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(vertical = 2.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            SectionHeader("PC QUEUE [${pcItems.size}]")
                            if (isOnline && pcItems.any { it.state == "ready" }) {
                                CompactActionButton(
                                    label = "START ALL",
                                    accent = true,
                                    onClick = { scope.launch { runCatching { app.api.startAll(config) } } },
                                )
                            }
                        }
                        Row(
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            SectionHeader(
                                text = "OFFLINE [${pending.size}]",
                                color = if (pending.isNotEmpty()) UpscalerColors.Warn else UpscalerColors.Weak,
                            )
                            if (pending.isNotEmpty()) {
                                CompactActionButton(
                                    label = "SYNC",
                                    accent = false,
                                    onClick = { app.syncNow() },
                                )
                            }
                        }
                    }
                }

                // Unpaired onboarding card
                if (!config.isPaired) {
                    item(key = "unpaired-card") {
                        UpscalerCard {
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.SpaceBetween,
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                SectionHeader("PAIR WITH PC", color = UpscalerColors.Text)
                                StatusTag(text = "UNPAIRED", color = UpscalerColors.Warn, dot = true)
                            }
                            Text(
                                text = "Scan QR in Upscaler on Windows or enter private LAN IP.",
                                color = UpscalerColors.Weak,
                                fontSize = 12.sp,
                            )
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Button(
                                    modifier = Modifier.weight(1f).height(38.dp),
                                    shape = UpscalerRadii.Sharp,
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = UpscalerColors.Accent,
                                        contentColor = UpscalerColors.OnAccent,
                                    ),
                                    contentPadding = PaddingValues(horizontal = 10.dp),
                                    onClick = { qrLauncher.launch(Intent(context, PairActivity::class.java)) },
                                ) {
                                    Icon(
                                        imageVector = Icons.Default.QrCodeScanner,
                                        contentDescription = null,
                                        modifier = Modifier.size(16.dp),
                                    )
                                    Spacer(Modifier.width(6.dp))
                                    Text(
                                        text = "SCAN QR",
                                        fontFamily = FontFamily.Monospace,
                                        fontSize = 11.sp,
                                        fontWeight = FontWeight.Bold,
                                    )
                                }
                                OutlinedButton(
                                    modifier = Modifier.weight(1f).height(38.dp),
                                    shape = UpscalerRadii.Sharp,
                                    border = BorderStroke(1.dp, UpscalerColors.Border),
                                    colors = ButtonDefaults.outlinedButtonColors(
                                        containerColor = UpscalerColors.SurfaceAlt,
                                        contentColor = UpscalerColors.Text,
                                    ),
                                    contentPadding = PaddingValues(horizontal = 10.dp),
                                    onClick = {
                                        openSheetManualExpanded = true
                                        showPcSheet = true
                                    },
                                ) {
                                    Text(
                                        text = "MANUAL CONFIG",
                                        fontFamily = FontFamily.Monospace,
                                        fontSize = 11.sp,
                                        fontWeight = FontWeight.SemiBold,
                                    )
                                }
                            }
                        }
                    }
                }

                // Offline staged items
                items(pending, key = { "local-${it.id}" }) { item ->
                    OfflineStagedRow(
                        item = item,
                        onRemove = {
                            scope.launch {
                                MediaStager.deleteStagedFile(item)
                                app.db.dao().deleteById(item.id)
                            }
                        },
                    )
                }

                // PC queue items
                items(pcItems, key = { "pc-${it.id}" }) { item ->
                    PcQueueItemCard(
                        item = item,
                        config = config,
                        imageLoader = imageLoader,
                        onStart = { scope.launch { runCatching { app.api.startItem(config, item.id) }.onSuccess { followAgain(item) } } },
                        onCancel = { scope.launch { runCatching { app.api.cancelItem(config, item.id) } } },
                        onRetry = { scope.launch { runCatching { app.api.retryItem(config, item.id) }.onSuccess { followAgain(item) } } },
                        onRemove = { scope.launch { runCatching { app.api.removeItem(config, item.id) } } },
                        onPlay = item.key?.takeIf { item.phone == app.prefs.phoneTag }?.let { key ->
                            { context.startActivity(PlayerActivity.intent(context, key, item.outputName ?: item.name, item.kind)) }
                        },
                        onSave = { onDone ->
                            withGallery({
                                scope.launch {
                                    val msg = runCatching { GallerySaver.saveItem(context, item) }
                                        .getOrElse { "Save failed: ${it.message}" }
                                    onDone()
                                    Toast.makeText(context, msg, Toast.LENGTH_LONG).show()
                                }
                            }, onDone)
                        },
                    )
                }

                // Clean minimal empty state when paired & queue empty
                if (config.isPaired && pcItems.isEmpty() && pending.isEmpty()) {
                    item(key = "empty-queue") {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(top = 12.dp)
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.Panel)
                                .border(1.dp, UpscalerColors.Divider, UpscalerRadii.Sharp)
                                .padding(horizontal = 16.dp, vertical = 28.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = "QUEUE EMPTY · DROP URL OR MEDIA ABOVE",
                                color = UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 11.sp,
                                letterSpacing = 0.8.sp,
                                textAlign = TextAlign.Center,
                            )
                        }
                    }
                }
            }
        }
    }

    if (showPcSheet) {
        PcTelemetrySheet(
            app = app,
            config = config,
            health = health,
            online = isOnline,
            discovered = discovered,
            initialManualExpanded = openSheetManualExpanded,
            note = sheetNote,
            onNoteChange = { sheetNote = it },
            onScanQr = { qrLauncher.launch(Intent(context, PairActivity::class.java)) },
            onDismiss = { showPcSheet = false },
        )
    }
}

@Composable
private fun CommandDeckTopBar(
    subtitle: String,
    online: Boolean,
    onOpenLibrary: (() -> Unit)?,
    onOpenPcSheet: () -> Unit,
    onRefresh: () -> Unit,
) {
    Surface(color = UpscalerColors.Panel) {
        Column(modifier = Modifier.fillMaxWidth().statusBarsPadding()) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(54.dp)
                    .padding(horizontal = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Row(
                    modifier = Modifier.weight(1f),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    BrandMark()
                    Column {
                        Text(
                            text = "UPSCALER",
                            color = UpscalerColors.Text,
                            fontWeight = FontWeight.Bold,
                            fontSize = 15.sp,
                            letterSpacing = 1.sp,
                            maxLines = 1,
                        )
                        Text(
                            text = subtitle,
                            color = UpscalerColors.Weak,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 10.sp,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    onOpenLibrary?.let { open ->
                        Row(
                            modifier = Modifier
                                .height(34.dp)
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.SurfaceAlt)
                                .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                                .clickable(onClick = open)
                                .padding(horizontal = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text(
                                text = "LIBRARY",
                                color = UpscalerColors.Text,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 11.sp,
                                fontWeight = FontWeight.SemiBold,
                                letterSpacing = 0.5.sp,
                            )
                        }
                    }
                    Row(
                        modifier = Modifier
                            .height(34.dp)
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.SurfaceAlt)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .clickable(onClick = onOpenPcSheet)
                            .padding(horizontal = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Box(
                            modifier = Modifier
                                .size(6.dp)
                                .clip(CircleShape)
                                .background(if (online) UpscalerColors.Good else UpscalerColors.Weak)
                        )
                        Text(
                            text = "LAN · PC",
                            color = UpscalerColors.Text,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.SemiBold,
                            letterSpacing = 0.5.sp,
                        )
                    }
                    Box(
                        modifier = Modifier
                            .size(34.dp)
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.SurfaceAlt)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .clickable(onClick = onRefresh),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = Icons.Default.Refresh,
                            contentDescription = "Refresh",
                            tint = UpscalerColors.Weak,
                            modifier = Modifier.size(17.dp),
                        )
                    }
                }
            }
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
        }
    }
}

@Composable
private fun QuickIngestCommandStrip(
    app: UpscalerApp,
    urlInput: String,
    onUrlChange: (String) -> Unit,
    mode: IngestMode,
    onModeSelect: (IngestMode) -> Unit,
    online: Boolean,
    busy: Boolean,
    inspecting: Boolean,
    inspected: LinkInfo?,
    error: String?,
    onDismissInfo: () -> Unit,
    onDismissError: () -> Unit,
    onPaste: () -> Unit,
    onPickMedia: () -> Unit,
    onInspect: () -> Unit,
    onSend: () -> Unit,
    onCreate: (() -> Unit)?,
) {
    var inputFocused by remember { mutableStateOf(false) }

    Surface(color = UpscalerColors.Panel) {
        Column(modifier = Modifier.fillMaxWidth()) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 12.dp, vertical = 10.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                // Row 1: URL input + PASTE + +MEDIA
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Row(
                        modifier = Modifier
                            .weight(1f)
                            .height(36.dp)
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(
                                width = 1.dp,
                                color = if (inputFocused) UpscalerColors.Accent else UpscalerColors.Border,
                                shape = UpscalerRadii.Sharp,
                            )
                            .padding(horizontal = 9.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Box(
                            modifier = Modifier.weight(1f),
                            contentAlignment = Alignment.CenterStart,
                        ) {
                            if (urlInput.isEmpty()) {
                                Text(
                                    text = "Paste URL or share link…",
                                    color = UpscalerColors.Weak,
                                    fontFamily = FontFamily.Monospace,
                                    fontSize = 12.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                            BasicTextField(
                                value = urlInput,
                                onValueChange = onUrlChange,
                                singleLine = true,
                                cursorBrush = SolidColor(UpscalerColors.Accent),
                                textStyle = TextStyle(
                                    color = UpscalerColors.Text,
                                    fontFamily = FontFamily.Monospace,
                                    fontSize = 12.sp,
                                ),
                                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                                keyboardActions = KeyboardActions(onSend = { onSend() }),
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .onFocusChanged { inputFocused = it.isFocused },
                            )
                        }
                        if (urlInput.isNotEmpty()) {
                            Icon(
                                imageVector = Icons.Default.Close,
                                contentDescription = "Clear URL",
                                tint = UpscalerColors.Weak,
                                modifier = Modifier
                                    .size(16.dp)
                                    .clickable { onUrlChange("") },
                            )
                        }
                    }

                    CommandStripButton(
                        label = "PASTE",
                        enabled = !busy,
                        onClick = onPaste,
                    )
                    CommandStripButton(
                        label = "+MEDIA",
                        enabled = !busy,
                        onClick = onPickMedia,
                    )
                }

                // Optional compact Link Info strip
                if (inspecting) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .padding(horizontal = 9.dp, vertical = 6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        CircularProgressIndicator(
                            strokeWidth = 1.5.dp,
                            color = UpscalerColors.Accent,
                            modifier = Modifier.size(12.dp),
                        )
                        Text(
                            text = "PROBING LINK…",
                            color = UpscalerColors.Weak,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                        )
                    }
                } else if (inspected != null) {
                    val telemetry = buildList {
                        if (inspected.site.isNotBlank()) add(inspected.site)
                        inspected.height?.let { add("${it}p") }
                        inspected.fps?.let { add("${it.toInt()}fps") }
                        inspected.seconds?.let { add(Formatters.duration(it.toLong())) }
                        inspected.sizeBytes?.let { add(Formatters.bytes(it)) }
                    }.joinToString(" · ")
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .padding(horizontal = 9.dp, vertical = 6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Column(
                            modifier = Modifier.weight(1f),
                            verticalArrangement = Arrangement.spacedBy(2.dp),
                        ) {
                            if (telemetry.isNotBlank()) {
                                Text(
                                    text = telemetry,
                                    color = UpscalerColors.Good,
                                    fontFamily = FontFamily.Monospace,
                                    fontSize = 10.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                            if (inspected.title.isNotBlank()) {
                                Text(
                                    text = inspected.title,
                                    color = UpscalerColors.Text,
                                    fontSize = 12.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                        Icon(
                            imageVector = Icons.Default.Close,
                            contentDescription = "Dismiss link info",
                            tint = UpscalerColors.Weak,
                            modifier = Modifier
                                .size(16.dp)
                                .clickable(onClick = onDismissInfo),
                        )
                    }
                }

                if (error != null) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(1.dp, UpscalerColors.Bad.copy(alpha = 0.65f), UpscalerRadii.Sharp)
                            .padding(horizontal = 9.dp, vertical = 5.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = error,
                            color = UpscalerColors.Bad,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 10.sp,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        Icon(
                            imageVector = Icons.Default.Close,
                            contentDescription = "Dismiss error",
                            tint = UpscalerColors.Bad,
                            modifier = Modifier
                                .size(15.dp)
                                .clickable(onClick = onDismissError),
                        )
                    }
                }

                // Row 2: SegmentedModeBar + optional INFO + Signal Red SEND
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    SegmentedModeBar(
                        selected = mode,
                        onSelect = onModeSelect,
                        modifier = Modifier.weight(1f),
                    )
                    if (urlInput.isNotBlank()) {
                        CommandStripButton(
                            label = "INFO",
                            enabled = online && !inspecting && !busy,
                            onClick = onInspect,
                        )
                    }
                    val sendEnabled = urlInput.isNotBlank() && !busy
                    Box(
                        modifier = Modifier
                            .height(36.dp)
                            .clip(UpscalerRadii.Sharp)
                            .background(if (sendEnabled) UpscalerColors.Accent else UpscalerColors.AccentSoft)
                            .border(
                                1.dp,
                                if (sendEnabled) UpscalerColors.Accent else UpscalerColors.Border,
                                UpscalerRadii.Sharp,
                            )
                            .clickable(enabled = sendEnabled, onClick = onSend)
                            .padding(horizontal = 13.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = "SEND",
                            color = if (sendEnabled) UpscalerColors.OnAccent else UpscalerColors.Weak,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.Bold,
                            letterSpacing = 0.5.sp,
                        )
                    }
                }
                WishBar(app, mode)
                if (onCreate != null) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(36.dp)
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.SurfaceAlt)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .clickable(onClick = onCreate),
                        horizontalArrangement = Arrangement.Center,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = "CREATE A PICTURE",
                            color = UpscalerColors.Text,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.SemiBold,
                            letterSpacing = 0.5.sp,
                        )
                    }
                }
            }
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
        }
    }
}

@Composable
private fun CommandStripButton(
    label: String,
    enabled: Boolean,
    onClick: () -> Unit,
) {
    Box(
        modifier = Modifier
            .height(36.dp)
            .clip(UpscalerRadii.Sharp)
            .background(UpscalerColors.SurfaceAlt)
            .border(
                1.dp,
                if (enabled) UpscalerColors.Border else UpscalerColors.Divider,
                UpscalerRadii.Sharp,
            )
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = 9.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = label,
            color = if (enabled) UpscalerColors.Text else UpscalerColors.Weak,
            fontFamily = FontFamily.Monospace,
            fontSize = 11.sp,
            fontWeight = FontWeight.SemiBold,
            letterSpacing = 0.4.sp,
        )
    }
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
            .height(28.dp)
            .clip(UpscalerRadii.Sharp)
            .background(bg)
            .border(1.dp, borderColor, UpscalerRadii.Sharp)
            .clickable(enabled = enabled, onClick = onClick)
            .padding(horizontal = 9.dp),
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

@Composable
private fun OfflineStagedRow(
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
                    add(if (item.isMake) "PICTURE TO MAKE" else modeShortLabel(item.mode))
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
                    .size(28.dp)
                    .clip(UpscalerRadii.Sharp)
                    .clickable(onClick = onRemove),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = Icons.Default.Close,
                    contentDescription = "Remove staged item",
                    tint = UpscalerColors.Weak,
                    modifier = Modifier.size(16.dp),
                )
            }
        }
    }
}

@Composable
private fun PcQueueItemCard(
    item: PcQueueItem,
    config: ServerConfig,
    imageLoader: coil.ImageLoader,
    onStart: () -> Unit,
    onCancel: () -> Unit,
    onRetry: () -> Unit,
    onRemove: () -> Unit,
    onPlay: (() -> Unit)?,
    onSave: (onDone: () -> Unit) -> Unit,
) {
    var saving by remember { mutableStateOf(false) }
    val (stateText, stateColor) = prettyState(item.state)
    val isActive = item.state == "working" || item.state == "downloading"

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
                // 68x42dp 4dp-rounded authenticated Coil thumbnail
                Box(
                    modifier = Modifier
                        .size(width = 68.dp, height = 42.dp)
                        .clip(UpscalerRadii.Sharp)
                        .background(UpscalerColors.SurfaceAlt)
                        .border(1.dp, UpscalerColors.Divider, UpscalerRadii.Sharp),
                    contentAlignment = Alignment.Center,
                ) {
                    if (item.hasThumbnail) {
                        AsyncImage(
                            model = "${config.baseUrl}/api/v1/items/${item.id}/thumbnail",
                            imageLoader = imageLoader,
                            contentDescription = null,
                            contentScale = ContentScale.Crop,
                            modifier = Modifier.fillMaxSize(),
                        )
                    } else {
                        Icon(
                            imageVector = if (item.kind == "image") Icons.Default.PhotoLibrary else Icons.Default.Link,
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
                                label = if (saving) "…" else "SAVE",
                                accent = true,
                                enabled = !saving,
                                onClick = {
                                    saving = true
                                    onSave { saving = false }
                                },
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
                            .size(28.dp)
                            .clip(UpscalerRadii.Sharp)
                            .clickable(onClick = onRemove),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = Icons.Default.Delete,
                            contentDescription = "Delete item",
                            tint = UpscalerColors.Weak,
                            modifier = Modifier.size(16.dp),
                        )
                    }
                }
            }

            if (isActive) {
                val frac = item.fraction
                if (frac != null) {
                    LinearProgressIndicator(
                        progress = { frac.coerceIn(0f, 1f) },
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(3.dp)
                            .clip(RoundedCornerShape(1.dp)),
                        color = UpscalerColors.Accent,
                        trackColor = UpscalerColors.Divider,
                        gapSize = 0.dp,
                        drawStopIndicator = {},
                    )
                } else {
                    LinearProgressIndicator(
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(3.dp)
                            .clip(RoundedCornerShape(1.dp)),
                        color = UpscalerColors.Accent,
                        trackColor = UpscalerColors.Divider,
                    )
                }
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

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
private fun PcTelemetrySheet(
    app: UpscalerApp,
    config: ServerConfig,
    health: PcHealth?,
    online: Boolean,
    discovered: List<DiscoveredPc>,
    initialManualExpanded: Boolean,
    note: String?,
    onNoteChange: (String?) -> Unit,
    onScanQr: () -> Unit,
    onDismiss: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)

    var host by remember(config.host) { mutableStateOf(config.host) }
    var port by remember(config.port) { mutableStateOf(config.port.toString()) }
    var token by remember(config.token) { mutableStateOf(config.token) }
    var showToken by remember { mutableStateOf(false) }
    var showManual by remember(config.isPaired, initialManualExpanded) {
        mutableStateOf(!config.isPaired || initialManualExpanded)
    }
    var updatingYtdlp by remember { mutableStateOf(false) }

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        shape = UpscalerRadii.SheetTop,
        containerColor = UpscalerColors.Panel,
        contentColor = UpscalerColors.Text,
        scrimColor = Color(0xB3000000),
        dragHandle = {
            Column(
                modifier = Modifier.fillMaxWidth(),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
                Spacer(Modifier.height(10.dp))
                Box(
                    modifier = Modifier
                        .width(36.dp)
                        .height(3.dp)
                        .clip(RoundedCornerShape(2.dp))
                        .background(UpscalerColors.Border)
                )
                Spacer(Modifier.height(6.dp))
            }
        },
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .navigationBarsPadding()
                .imePadding()
                .padding(horizontal = 16.dp, vertical = 6.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            // Header: hostname + host:port + ONLINE/OFFLINE tag
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    Text(
                        text = health?.hostName ?: config.pcName,
                        color = UpscalerColors.Text,
                        fontWeight = FontWeight.Bold,
                        fontSize = 16.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = if (config.isPaired) "${config.host}:${config.port}" else "NO LAN TARGET",
                        color = UpscalerColors.Weak,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                    )
                }
                StatusTag(
                    text = if (online) "ONLINE" else "OFFLINE",
                    color = if (online) UpscalerColors.Good else UpscalerColors.Weak,
                    dot = true,
                )
            }

            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Divider)

            // Telemetry strip + hardware tags
            if (health != null) {
                val telemetryLine = buildList {
                    if (health.gpu.isNotBlank()) add(health.gpu)
                    health.freeDownloadBytes?.let { add("${Formatters.bytes(it)} FREE") }
                }.joinToString(" · ")
                if (telemetryLine.isNotBlank()) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .padding(horizontal = 10.dp, vertical = 8.dp),
                    ) {
                        Text(
                            text = telemetryLine,
                            color = UpscalerColors.Text,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                        )
                    }
                }

                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    health.aiEngine?.takeIf { it.isNotBlank() }?.let { engine ->
                        StatusTag(text = engine.uppercase(), color = UpscalerColors.Accent)
                    }
                    if (health.hasNvenc) {
                        StatusTag(text = "NVENC", color = UpscalerColors.Good)
                    }
                    StatusTag(
                        text = "YT-DLP",
                        color = if (health.ytdlpReady) UpscalerColors.Good else UpscalerColors.Weak,
                    )
                    StatusTag(
                        text = "DENO",
                        color = if (health.denoReady) UpscalerColors.Good else UpscalerColors.Weak,
                    )
                    StatusTag(
                        text = "COMFYUI",
                        color = if (health.comfyReady) UpscalerColors.Good else UpscalerColors.Weak,
                    )
                }
            } else {
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(UpscalerRadii.Sharp)
                        .background(UpscalerColors.Bg)
                        .border(1.dp, UpscalerColors.Divider, UpscalerRadii.Sharp)
                        .padding(horizontal = 10.dp, vertical = 8.dp),
                ) {
                    Text(
                        text = "HOST UNREACHABLE · OPEN UPSCALER ON WINDOWS LAN",
                        color = UpscalerColors.Weak,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 10.sp,
                    )
                }
            }

            // Discovered LAN PCs (mDNS / NSD)
            if (discovered.isNotEmpty()) {
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Icon(
                            imageVector = Icons.Default.Wifi,
                            contentDescription = null,
                            tint = UpscalerColors.Good,
                            modifier = Modifier.size(14.dp),
                        )
                        SectionHeader("LAN DISCOVERED [${discovered.size}]")
                    }
                    discovered.forEach { pc ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.Bg)
                                .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                                .padding(horizontal = 10.dp, vertical = 7.dp),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text(
                                    text = pc.name,
                                    color = UpscalerColors.Text,
                                    fontWeight = FontWeight.Medium,
                                    fontSize = 13.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                Text(
                                    text = "${pc.host}:${pc.port}",
                                    color = UpscalerColors.Weak,
                                    fontFamily = FontFamily.Monospace,
                                    fontSize = 10.sp,
                                )
                            }
                            CompactActionButton(
                                label = "USE IP",
                                accent = false,
                                onClick = {
                                    host = pc.host
                                    port = pc.port.toString()
                                    if (config.token.isNotEmpty()) {
                                        app.vault.save(config.copy(host = pc.host, port = pc.port, pcName = pc.name))
                                        IngestWorker.enqueue(context)
                                        onNoteChange("UPDATED HOST · ${pc.host}:${pc.port}")
                                    } else {
                                        showManual = true
                                    }
                                },
                            )
                        }
                    }
                }
            }

            // 2-column action row: SCAN QR + UPD YT-DLP
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Button(
                    modifier = Modifier.weight(1f).height(40.dp),
                    shape = UpscalerRadii.Sharp,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = UpscalerColors.Accent,
                        contentColor = UpscalerColors.OnAccent,
                    ),
                    contentPadding = PaddingValues(horizontal = 10.dp),
                    onClick = onScanQr,
                ) {
                    Icon(
                        imageVector = Icons.Default.QrCodeScanner,
                        contentDescription = null,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(Modifier.width(6.dp))
                    Text(
                        text = "SCAN QR",
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.Bold,
                    )
                }
                OutlinedButton(
                    modifier = Modifier.weight(1f).height(40.dp),
                    shape = UpscalerRadii.Sharp,
                    border = BorderStroke(
                        1.dp,
                        if (online && !updatingYtdlp) UpscalerColors.Border else UpscalerColors.Divider,
                    ),
                    colors = ButtonDefaults.outlinedButtonColors(
                        containerColor = UpscalerColors.SurfaceAlt,
                        contentColor = UpscalerColors.Text,
                        disabledContainerColor = UpscalerColors.SurfaceAlt,
                        disabledContentColor = UpscalerColors.Weak,
                    ),
                    enabled = online && !updatingYtdlp,
                    contentPadding = PaddingValues(horizontal = 10.dp),
                    onClick = {
                        updatingYtdlp = true
                        onNoteChange("UPDATING YT-DLP…")
                        scope.launch {
                            val res = runCatching { app.api.updateYtdlp(config) }.getOrElse { it.message ?: "Update failed" }
                            onNoteChange(res)
                            updatingYtdlp = false
                        }
                    },
                ) {
                    Text(
                        text = if (updatingYtdlp) "UPDATING…" else "UPD YT-DLP",
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                }
            }

            // Feedback line
            note?.takeIf { it.isNotBlank() }?.let { msg ->
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(UpscalerRadii.Sharp)
                        .background(UpscalerColors.Bg)
                        .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                        .padding(horizontal = 10.dp, vertical = 7.dp),
                ) {
                    Text(
                        text = msg,
                        color = UpscalerColors.Text,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 10.sp,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }

            PcSwitches(app)
            BubbleSwitch(app)
            TileRow()
            OutlinedButton(
                modifier = Modifier.fillMaxWidth().height(40.dp),
                shape = UpscalerRadii.Sharp,
                border = BorderStroke(1.dp, UpscalerColors.Border),
                colors = ButtonDefaults.outlinedButtonColors(
                    containerColor = UpscalerColors.SurfaceAlt,
                    contentColor = UpscalerColors.Text,
                ),
                onClick = { context.startActivity(Intent(context, CheckActivity::class.java)) },
            ) {
                Text(
                    text = stringResource(R.string.check_open),
                    fontFamily = FontFamily.Monospace,
                    fontSize = 11.sp,
                    fontWeight = FontWeight.SemiBold,
                )
            }

            // Collapsible MANUAL LAN CONFIG accordion
            Surface(
                modifier = Modifier.fillMaxWidth(),
                shape = UpscalerRadii.Sharp,
                color = UpscalerColors.Bg,
                border = BorderStroke(1.dp, UpscalerColors.Border),
            ) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { showManual = !showManual }
                            .padding(horizontal = 12.dp, vertical = 10.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        SectionHeader("MANUAL LAN CONFIG", color = UpscalerColors.Text)
                        Icon(
                            imageVector = if (showManual) Icons.Default.ExpandLess else Icons.Default.ExpandMore,
                            contentDescription = if (showManual) "Collapse manual config" else "Expand manual config",
                            tint = UpscalerColors.Weak,
                            modifier = Modifier.size(18.dp),
                        )
                    }

                    AnimatedVisibility(visible = showManual) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(start = 12.dp, end = 12.dp, bottom = 12.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Divider)
                            val fieldColors = OutlinedTextFieldDefaults.colors(
                                focusedBorderColor = UpscalerColors.Accent,
                                unfocusedBorderColor = UpscalerColors.Border,
                                focusedContainerColor = UpscalerColors.Panel,
                                unfocusedContainerColor = UpscalerColors.Panel,
                                focusedTextColor = UpscalerColors.Text,
                                unfocusedTextColor = UpscalerColors.Text,
                                focusedLabelColor = UpscalerColors.Accent,
                                unfocusedLabelColor = UpscalerColors.Weak,
                                cursorColor = UpscalerColors.Accent,
                            )
                            val monoStyle = TextStyle(
                                fontFamily = FontFamily.Monospace,
                                fontSize = 12.sp,
                            )
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                OutlinedTextField(
                                    value = host,
                                    onValueChange = { host = it },
                                    label = { Text("HOST IP", fontFamily = FontFamily.Monospace, fontSize = 10.sp) },
                                    singleLine = true,
                                    textStyle = monoStyle,
                                    shape = UpscalerRadii.Sharp,
                                    colors = fieldColors,
                                    modifier = Modifier.weight(2f),
                                )
                                OutlinedTextField(
                                    value = port,
                                    onValueChange = { port = it },
                                    label = { Text("PORT", fontFamily = FontFamily.Monospace, fontSize = 10.sp) },
                                    singleLine = true,
                                    textStyle = monoStyle,
                                    shape = UpscalerRadii.Sharp,
                                    colors = fieldColors,
                                    modifier = Modifier.weight(1f),
                                )
                            }
                            OutlinedTextField(
                                value = token,
                                onValueChange = { token = it },
                                label = { Text("BEARER TOKEN", fontFamily = FontFamily.Monospace, fontSize = 10.sp) },
                                singleLine = true,
                                textStyle = monoStyle,
                                shape = UpscalerRadii.Sharp,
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
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Button(
                                    modifier = Modifier.weight(1f).height(38.dp),
                                    shape = UpscalerRadii.Sharp,
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = UpscalerColors.Accent,
                                        contentColor = UpscalerColors.OnAccent,
                                    ),
                                    onClick = {
                                        val p = port.toIntOrNull() ?: 7865
                                        if (!LanGuard.isPrivateLanHost(host)) {
                                            onNoteChange("PRIVATE LAN IPS ONLY (RFC-1918)")
                                            return@Button
                                        }
                                        app.pairWith(config.copy(host = host.trim(), port = p, token = token.trim()))
                                        onNoteChange("SAVED · ${host.trim()}:$p")
                                        showManual = false
                                    },
                                ) {
                                    Text(
                                        text = "SAVE",
                                        fontFamily = FontFamily.Monospace,
                                        fontSize = 11.sp,
                                        fontWeight = FontWeight.Bold,
                                    )
                                }
                                if (config.isPaired) {
                                    OutlinedButton(
                                        modifier = Modifier.weight(1f).height(38.dp),
                                        shape = UpscalerRadii.Sharp,
                                        border = BorderStroke(1.dp, UpscalerColors.Bad.copy(alpha = 0.65f)),
                                        colors = ButtonDefaults.outlinedButtonColors(
                                            containerColor = UpscalerColors.SurfaceAlt,
                                            contentColor = UpscalerColors.Bad,
                                        ),
                                        onClick = {
                                            app.vault.clearPairing()
                                            onNoteChange("UNPAIRED")
                                        },
                                    ) {
                                        Text(
                                            text = "UNPAIR",
                                            fontFamily = FontFamily.Monospace,
                                            fontSize = 11.sp,
                                            fontWeight = FontWeight.SemiBold,
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            }

            Spacer(Modifier.height(6.dp))
        }
    }
}
