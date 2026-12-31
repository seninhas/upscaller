package com.upscaler.companion.ui

import android.Manifest
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import androidx.work.WorkManager
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.LinkInfo
import com.upscaler.companion.data.LinkRules
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PairingUri
import com.upscaler.companion.data.PcHealth
import com.upscaler.companion.data.PcQueueItem
import com.upscaler.companion.data.ReconnectPause
import com.upscaler.companion.data.SentItemEntity
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.ShareTextParser
import com.upscaler.companion.work.BackupWorker
import com.upscaler.companion.work.IngestWorker
import com.upscaler.companion.work.PostWorker
import com.upscaler.companion.work.SaveWorker
import com.upscaler.companion.work.Widget
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/** Internal navigation routes hosted inside [MainActivity]. */
sealed class Route(val key: String) {
    data object Deck : Route("deck")
    data object Library : Route("library")
    data object Create : Route("create")

    /** The library, open at what the PC sent. */
    data object Received : Route("received")
    data object Pair : Route("pair")
    data object Check : Route("check")

    companion object {
        fun fromKey(key: String?): Route = when (key) {
            Library.key -> Library
            Create.key -> Create
            Received.key -> Received
            Pair.key -> Pair
            Check.key -> Check
            else -> Deck
        }
    }
}

class MainActivity : ComponentActivity() {
    /** From a link that opened the app. Any web page can hold one, so it needs the user's OK. */
    private var askToPair by mutableStateOf<PairingUri?>(null)

    /** Deep-link navigation request (e.g. tapping a "Finished" notification to open Library). */
    private var requestedRoute by mutableStateOf<Route?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(
            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
        )
        super.onCreate(savedInstanceState)
        handleIncomingIntent(intent)
        setContent {
            UpscalerTheme {
                val app = application as UpscalerApp
                val config by app.vault.config.collectAsState()
                val features by app.prefs.features.collectAsState()
                val pending by app.db.dao().observeAll().collectAsState(initial = emptyList())
                var pcQueueCount by rememberSaveable { mutableIntStateOf(0) }
                var backStackKeys by rememberSaveable { mutableStateOf(listOf(Route.Deck.key)) }
                var pairFeedback by remember { mutableStateOf<String?>(null) }

                fun push(route: Route) {
                    if (backStackKeys.lastOrNull() != route.key) {
                        backStackKeys = backStackKeys + route.key
                    }
                }

                fun selectTopDestination(route: Route) {
                    if (route != Route.Deck && !config.isPaired) {
                        Toast.makeText(this@MainActivity, "Pair with PC first", Toast.LENGTH_SHORT).show()
                        return
                    }
                    backStackKeys = if (route == Route.Deck) {
                        listOf(Route.Deck.key)
                    } else {
                        listOf(Route.Deck.key, route.key)
                    }
                }

                fun pop() {
                    if (backStackKeys.size > 1) {
                        backStackKeys = backStackKeys.dropLast(1)
                    }
                }

                LaunchedEffect(requestedRoute) {
                    val target = requestedRoute ?: return@LaunchedEffect
                    requestedRoute = null
                    if (target == Route.Deck) {
                        backStackKeys = listOf(Route.Deck.key)
                    } else {
                        backStackKeys = listOf(Route.Deck.key, target.key)
                    }
                }

                BackHandler(enabled = backStackKeys.size > 1) { pop() }

                val currentRoute = Route.fromKey(backStackKeys.lastOrNull())
                if (currentRoute != Route.Deck && AppPrefs.OUTBOX in features) HearThePc(app, config)
                val showCreateTab = config.isPaired || AppPrefs.MAKE in features || AppPrefs.CUBICULUM_FILMS in features
                val showLibraryTab = config.isPaired || AppPrefs.LIBRARY in features
                val totalQueueCount = pcQueueCount + pending.size

                val bottomBar: @Composable () -> Unit = {
                    NuntiusBottomBar(
                        activeRoute = currentRoute,
                        queueCount = totalQueueCount,
                        showCreate = showCreateTab,
                        showLibrary = showLibraryTab,
                        onSelect = { selectTopDestination(it) },
                    )
                }

                when (currentRoute) {
                    Route.Deck -> CompanionCommandDeck(
                        app = app,
                        externalSheetNote = pairFeedback,
                        onConsumeExternalSheetNote = { pairFeedback = null },
                        onNavigate = { push(it) },
                        onPcQueueCountChanged = { pcQueueCount = it },
                        bottomBar = bottomBar,
                    )
                    Route.Library -> LibraryScreen(
                        app = app,
                        onBack = { pop() },
                        hasBottomBar = true,
                        bottomBar = bottomBar,
                    )
                    Route.Received -> LibraryScreen(
                        app = app,
                        onBack = { pop() },
                        hasBottomBar = true,
                        bottomBar = bottomBar,
                        start = LibraryTab.RECEIVED,
                    )
                    Route.Create -> CreateScreen(
                        app = app,
                        onBack = { pop() },
                        hasBottomBar = true,
                        bottomBar = bottomBar,
                    )
                    Route.Check -> CheckScreen(app = app, onBack = { pop() })
                    Route.Pair -> PairScreen(
                        onResult = { raw ->
                            val parsed = PairingUri.parse(raw)
                            if (parsed != null) {
                                pair(parsed)
                                pairFeedback = "PAIRED · ${parsed.name} (${parsed.host}:${parsed.port})"
                            } else {
                                pairFeedback = "INVALID OR NON-LAN QR CODE"
                                Toast.makeText(this@MainActivity, "Invalid or non-LAN QR code", Toast.LENGTH_SHORT).show()
                            }
                            pop()
                        },
                        onCancel = { pop() },
                    )
                }

                askToPair?.let { pc ->
                    PairDialog(pc, onPair = { answered(); pair(pc) }, onDismiss = { answered() })
                }
            }
        }
    }

    override fun onStart() {
        super.onStart()
        (application as UpscalerApp).onActivityStarted()
    }

    override fun onStop() {
        super.onStop()
        val app = application as UpscalerApp
        app.onActivityStopped(isChangingConfigurations)
        if (!isChangingConfigurations) {
            app.resumeFollowIfNeeded()
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleIncomingIntent(intent)
    }

    private fun handleIncomingIntent(intent: Intent?) {
        if (intent == null) return
        intent.getStringExtra(EXTRA_ROUTE)?.let { key ->
            requestedRoute = Route.fromKey(key)
        }
        val data = intent.dataString ?: return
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
                lanHost = parsed.host,
                port = parsed.port,
                token = parsed.token,
                pcName = parsed.name,
                defaultMode = app.vault.current().defaultMode,
                tailscaleHost = parsed.tailscaleHost,
                spkiSha256 = parsed.spkiSha256,
            )
        )
        Toast.makeText(this, "Paired with ${parsed.name}", Toast.LENGTH_SHORT).show()
    }

    companion object {
        private const val EXTRA_ROUTE = "route"

        fun intent(context: Context, route: Route = Route.Deck): Intent =
            Intent(context, MainActivity::class.java).putExtra(EXTRA_ROUTE, route.key)

        fun received(context: Context): Intent = intent(context, Route.Received)
    }
}

/** The deck listens to the PC itself. On the other screens this does, so that things arrive at once there too. */
@Composable
private fun HearThePc(app: UpscalerApp, config: ServerConfig) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(config.lanHost, config.tailscaleHost, config.port, config.token, config.spkiSha256) {
        if (!config.isPaired) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            val pause = ReconnectPause()
            while (true) {
                app.router.resolve(config)
                val lost = CompletableDeferred<Unit>()
                val source = app.api.subscribeEvents(
                    cfg = app.vault.current(),
                    onSnapshot = {},
                    onUpdated = {},
                    onRemoved = {},
                    onOutbox = { tag -> if (tag == app.prefs.phoneTag) app.receiveNow() },
                    onStateChanged = { connected ->
                        if (connected) {
                            pause.reset()
                            // Something may have been sent in between.
                            app.receiveNow()
                        } else {
                            lost.complete(Unit)
                        }
                    },
                )
                try {
                    if (source != null) lost.await()
                } finally {
                    source?.cancel()
                }
                delay(pause.next())
            }
        }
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

@Composable
private fun CompanionCommandDeck(
    app: UpscalerApp,
    externalSheetNote: String?,
    onConsumeExternalSheetNote: () -> Unit,
    onNavigate: (Route) -> Unit,
    onPcQueueCountChanged: (Int) -> Unit,
    bottomBar: @Composable () -> Unit,
) {
    val context = LocalContext.current
    val clipboard = LocalClipboardManager.current
    val scope = rememberCoroutineScope()
    val config by app.vault.config.collectAsState()
    val pending by app.db.dao().observeAll().collectAsState(initial = emptyList())
    val discovered by app.discovery.found.collectAsState()
    val withGallery = rememberGalleryAccess()
    val features by app.prefs.features.collectAsState()
    var choosing by rememberSaveable { mutableStateOf<String?>(null) }
    var pictures by rememberSaveable { mutableStateOf(false) }
    var ingestExpanded by rememberSaveable { mutableStateOf(true) }
    var pendingDeleteItem by remember { mutableStateOf<PcQueueItem?>(null) }

    // Collect SaveWorker states once for all PC queue cards.
    val allSaves by remember(context) {
        WorkManager.getInstance(context).getWorkInfosByTagFlow(SaveWorker.TAG)
    }.collectAsState(initial = emptyList())
    val saveStates = remember(allSaves) {
        buildMap {
            for (info in allSaves) {
                val key = SaveWorker.extractKey(info) ?: continue
                put(key, info.state)
            }
        }
    }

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

    LaunchedEffect(pcItems.size) {
        onPcQueueCountChanged(pcItems.size)
    }

    // Quick-Ingest strip state (survives rotation)
    var urlInput by rememberSaveable { mutableStateOf("") }
    var mode by remember(config.defaultMode) { mutableStateOf(config.defaultMode) }
    val selectedPresetId by app.prefs.selectedPresetId.collectAsState()
    var inspected by remember { mutableStateOf<LinkInfo?>(null) }
    var inspecting by remember { mutableStateOf(false) }
    var ingestBusy by remember { mutableStateOf(false) }
    var ingestError by remember { mutableStateOf<String?>(null) }

    // PC Telemetry & Pairing sheet state (survives rotation)
    var showPcSheet by rememberSaveable { mutableStateOf(false) }
    var openSheetManualExpanded by rememberSaveable { mutableStateOf(false) }
    var sheetNote by rememberSaveable { mutableStateOf<String?>(null) }

    LaunchedEffect(externalSheetNote) {
        if (externalSheetNote != null) {
            sheetNote = externalSheetNote
            onConsumeExternalSheetNote()
        }
    }

    val mediaPicker = rememberLauncherForActivityResult(ActivityResultContracts.PickMultipleVisualMedia(20)) { uris ->
        if (uris.isEmpty()) return@rememberLauncherForActivityResult
        scope.launch {
            ingestBusy = true
            ingestError = null
            try {
                val activePreset = selectedPresetId?.takeIf { mode != com.upscaler.companion.data.IngestMode.DOWNLOAD_ONLY }
                val count = app.stageMedia(uris, mode, presetId = activePreset)
                val msg = if (isOnline) "Uploading $count file(s) to ${config.pcName}" else "Staged $count file(s) offline"
                Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                ingestError = e.message?.uppercase() ?: "FAILED TO STAGE MEDIA"
            } finally {
                ingestBusy = false
            }
        }
    }

    LaunchedEffect(config.pcName, config.isPaired) {
        // Only while the screen is visible, as looking around the network costs battery.
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            val handle = app.discovery.acquire { pc ->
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
                handle.close()
            }
        }
    }

    LaunchedEffect(config.lanHost, config.tailscaleHost, config.port, config.token, config.spkiSha256) {
        if (!config.isPaired || !LanGuard.isPrivateLanHost(config.activeHost())) {
            health = null
            pcItems = emptyList()
            return@LaunchedEffect
        }
        // Only while the screen is visible. Coming back to it connects at once.
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            app.foregroundDeckActive.set(true)
            val pause = ReconnectPause()
            try {
                while (true) {
                    app.router.resolve(config)
                    val activeCfg = app.vault.current()
                    launch {
                        health = runCatching { app.health(activeCfg) }.getOrNull()
                        if (health != null) {
                            PostWorker.schedule(app)
                            BackupWorker.schedule(app)
                            app.receiveNow()
                        }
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
                        cfg = activeCfg,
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
                        onOutbox = { tag -> if (tag == app.prefs.phoneTag) app.receiveNow() },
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
            } finally {
                app.foregroundDeckActive.set(false)
            }
        }
    }

    LaunchedEffect(pcItems, sseConnected) {
        if (sseConnected) Widget.progress(app, pcItems)
    }

    val extractedUrls = remember(urlInput) { ShareTextParser.extractUrls(urlInput) }
    val collection = extractedUrls.singleOrNull()?.takeIf { isOnline && canChoose(extractedUrls, features) }

    fun sendLinks(urls: List<String>) {
        scope.launch {
            ingestBusy = true
            ingestError = null
            val activePreset = selectedPresetId?.takeIf { mode != com.upscaler.companion.data.IngestMode.DOWNLOAD_ONLY }
            app.queueLinks(urls, mode, presetId = activePreset)
            urlInput = ""
            inspected = null
            ingestBusy = false
            val msg = if (isOnline) "Sent link to ${config.pcName}" else "Staged link offline"
            Toast.makeText(context, msg, Toast.LENGTH_SHORT).show()
        }
    }

    fun submitUrl() {
        val urls = extractedUrls
        if (urls.isEmpty()) {
            ingestError = "ENTER VALID HTTP(S) URL"
            return
        }
        // Unified with SendSheet: pure playlists/channels open PlaylistDialog; single-video playlist
        // links offer an explicit "CHOOSE FROM THE PLAYLIST" button while SEND sends just this video.
        if (collection != null && !LinkRules.namesOneVideo(collection)) {
            pictures = false
            choosing = collection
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
            val url = extractedUrls.firstOrNull() ?: urlInput.trim()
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

    pendingDeleteItem?.let { target ->
        ConfirmActionDialog(
            title = "REMOVE FROM QUEUE?",
            message = "Remove \"${target.name.ifBlank { "Item #${target.id}" }}\" from the PC queue?",
            confirmLabel = "REMOVE",
            onConfirm = {
                pendingDeleteItem = null
                scope.launch { runCatching { app.api.removeItem(config, target.id) } }
            },
            onDismiss = { pendingDeleteItem = null },
        )
    }

    Scaffold(
        containerColor = UpscalerColors.Bg,
        bottomBar = bottomBar,
        topBar = {
            CommandDeckTopBar(
                subtitle = if (config.isPaired) (health?.hostName ?: config.pcName).uppercase() else "UNPAIRED",
                online = isOnline,
                onOpenPcSheet = {
                    openSheetManualExpanded = !config.isPaired
                    showPcSheet = true
                },
                onRefresh = {
                    reconnect.trySend(Unit)
                    scope.launch {
                        if (config.isPaired) {
                            app.router.resolve(config, forceRefresh = true)
                            val activeCfg = app.vault.current()
                            health = runCatching { app.health(activeCfg) }.getOrNull()
                            pcItems = runCatching { app.api.items(activeCfg) }.getOrDefault(pcItems)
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
            // Collapsible Quick-Ingest Command Strip
            QuickIngestCommandStrip(
                app = app,
                expanded = ingestExpanded,
                onToggleExpanded = { ingestExpanded = !ingestExpanded },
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
                selectedPresetId = selectedPresetId,
                onSelectPreset = { app.prefs.setSelectedPresetId(it) },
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
                onScan = if (AppPrefs.OLD_PHOTOS in features) {
                    {
                        app.suppressNextStopLock.set(true)
                        context.startActivity(Intent(context, ScanActivity::class.java))
                    }
                } else {
                    null
                },
                onInspect = { probeUrl() },
                // Not `::submitUrl`: Compose takes two of those for the same, and would keep the first one,
                // from when nothing was typed yet.
                onSend = { submitUrl() },
                onChoosePlaylist = if (collection != null && LinkRules.namesOneVideo(collection)) {
                    {
                        pictures = false
                        choosing = collection
                    }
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
                                text = "Scan QR in Officina on Windows or enter private LAN IP.",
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
                                    onClick = { onNavigate(Route.Pair) },
                                ) {
                                    Icon(
                                        painter = painterResource(R.drawable.ic_qr_code_scanner),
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
                    val ownedKey = item.key?.takeIf { item.phone == app.prefs.phoneTag }
                    val saveWorkKey = ownedKey ?: SaveWorker.queueKey(item.id)
                    val filename = item.outputName ?: item.name.ifBlank { "upscaled_${item.id}" }
                    PcQueueItemCard(
                        item = item,
                        thumbnailUrl = if (item.hasThumbnail) app.api.thumbnailUrl(config, item.id) else null,
                        saveState = saveStates[saveWorkKey],
                        onStart = { scope.launch { runCatching { app.api.startItem(config, item.id) }.onSuccess { followAgain(item) } } },
                        onCancel = { scope.launch { runCatching { app.api.cancelItem(config, item.id) } } },
                        onRetry = { scope.launch { runCatching { app.api.retryItem(config, item.id) }.onSuccess { followAgain(item) } } },
                        onRemove = { pendingDeleteItem = item },
                        onPlay = ownedKey?.let { key ->
                            { context.startActivity(PlayerActivity.intent(context, key, filename, item.kind)) }
                        },
                        onSave = {
                            withGallery({
                                if (ownedKey != null) {
                                    SaveWorker.enqueue(context, ownedKey, filename, item.kind, byUser = true)
                                } else {
                                    SaveWorker.enqueueQueueItem(context, item.id, filename, item.kind, byUser = true)
                                }
                                Toast.makeText(context, "Saving to gallery…", Toast.LENGTH_SHORT).show()
                            }, {})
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
            onScanQr = {
                showPcSheet = false
                onNavigate(Route.Pair)
            },
            onOpenCheck = { onNavigate(Route.Check) },
            onDismiss = { showPcSheet = false },
        )
    }
}

/**
 * Crisp 52dp matte Cold Steel 3-destination industrial bottom navigation bar (`DECK` · `CREATE` · `LIBRARY`).
 */
@Composable
private fun NuntiusBottomBar(
    activeRoute: Route,
    queueCount: Int,
    showCreate: Boolean,
    showLibrary: Boolean,
    onSelect: (Route) -> Unit,
) {
    val haptic = LocalHapticFeedback.current
    Surface(color = UpscalerColors.Panel) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .navigationBarsPadding(),
        ) {
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Divider)
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(52.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                BottomNavItem(
                    label = "DECK",
                    badgeCount = queueCount,
                    selected = activeRoute == Route.Deck,
                    enabled = true,
                    modifier = Modifier.weight(1f),
                    onClick = {
                        if (activeRoute != Route.Deck) {
                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                            onSelect(Route.Deck)
                        }
                    },
                )
                if (showCreate) {
                    BottomNavItem(
                        label = "CREATE",
                        badgeCount = 0,
                        selected = activeRoute == Route.Create,
                        enabled = true,
                        modifier = Modifier.weight(1f),
                        onClick = {
                            if (activeRoute != Route.Create) {
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                onSelect(Route.Create)
                            }
                        },
                    )
                }
                if (showLibrary) {
                    BottomNavItem(
                        label = "LIBRARY",
                        badgeCount = 0,
                        selected = activeRoute == Route.Library || activeRoute == Route.Received,
                        enabled = true,
                        modifier = Modifier.weight(1f),
                        onClick = {
                            if (activeRoute != Route.Library) {
                                haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                onSelect(Route.Library)
                            }
                        },
                    )
                }
            }
        }
    }
}

@Composable
private fun BottomNavItem(
    label: String,
    badgeCount: Int,
    selected: Boolean,
    enabled: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    Box(
        modifier = modifier
            .height(52.dp)
            .clickable(enabled = enabled, onClick = onClick),
    ) {
        if (selected) {
            Box(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .fillMaxWidth(0.56f)
                    .height(2.dp)
                    .background(UpscalerColors.Accent),
            )
        }
        Row(
            modifier = Modifier.align(Alignment.Center),
            horizontalArrangement = Arrangement.spacedBy(5.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = label,
                color = if (selected) UpscalerColors.Text else UpscalerColors.Weak,
                fontFamily = FontFamily.Monospace,
                fontWeight = if (selected) FontWeight.Bold else FontWeight.Medium,
                fontSize = 11.sp,
                letterSpacing = 0.8.sp,
                maxLines = 1,
            )
            if (badgeCount > 0) {
                Box(
                    modifier = Modifier
                        .clip(UpscalerRadii.InnerSegment)
                        .background(if (selected) UpscalerColors.Accent else UpscalerColors.AccentSoft)
                        .border(
                            1.dp,
                            if (selected) UpscalerColors.Accent else UpscalerColors.Accent.copy(alpha = 0.55f),
                            UpscalerRadii.InnerSegment,
                        )
                        .padding(horizontal = 5.dp, vertical = 1.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Text(
                        text = if (badgeCount > 99) "99+" else "$badgeCount",
                        color = if (selected) UpscalerColors.OnAccent else UpscalerColors.Accent,
                        fontFamily = FontFamily.Monospace,
                        fontWeight = FontWeight.Bold,
                        fontSize = 9.sp,
                        maxLines = 1,
                    )
                }
            }
        }
    }
}

@Composable
private fun CommandDeckTopBar(
    subtitle: String,
    online: Boolean,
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
                            text = "NUNTIUS",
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
                    Row(
                        modifier = Modifier
                            .height(38.dp)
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
                            .size(38.dp)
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
                            modifier = Modifier.size(18.dp),
                        )
                    }
                }
            }
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
        }
    }
}
