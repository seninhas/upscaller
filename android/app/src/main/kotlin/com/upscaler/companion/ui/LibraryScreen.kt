package com.upscaler.companion.ui

import android.app.Activity
import android.app.KeyguardManager
import android.content.Context
import android.content.Intent
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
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
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.FileProvider
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import androidx.work.WorkInfo
import androidx.work.WorkManager
import coil.compose.AsyncImage
import coil.request.CachePolicy
import coil.request.ImageRequest
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.CopyPreset
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.LibraryItem
import com.upscaler.companion.data.LibraryKind
import com.upscaler.companion.data.LibrarySort
import com.upscaler.companion.data.LibraryView
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.data.fetchFinished
import com.upscaler.companion.work.GallerySaver
import com.upscaler.companion.work.SaveWorker
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

internal enum class LibraryTab { PHONE, RECEIVED, CUBICULUM }

/** What this phone sent and the PC has finished, plus the PC's Cubiculum gallery when available. */
@Composable
internal fun LibraryScreen(
    app: UpscalerApp,
    onBack: () -> Unit,
    hasBottomBar: Boolean = false,
    bottomBar: @Composable () -> Unit = {},
    start: LibraryTab = LibraryTab.PHONE,
) {
    val context = LocalContext.current
    val haptic = LocalHapticFeedback.current
    val scope = rememberCoroutineScope()
    val config by app.vault.config.collectAsState()
    val features by app.prefs.features.collectAsState()
    val hasCubiculum = AppPrefs.CUBICULUM_GALLERY in features
    val lifecycle = LocalLifecycleOwner.current.lifecycle

    var tab by rememberSaveable { mutableStateOf(start) }
    val received by app.prefs.received.collectAsState()
    val canReceive = AppPrefs.OUTBOX in features || received.isNotEmpty()
    val activeTab = when {
        tab == LibraryTab.CUBICULUM && !hasCubiculum -> LibraryTab.PHONE
        tab == LibraryTab.RECEIVED && !canReceive -> LibraryTab.PHONE
        else -> tab
    }

    var phoneItems by remember { mutableStateOf<List<LibraryItem>?>(null) }
    var cubiculumItems by remember { mutableStateOf<List<LibraryItem>?>(null) }
    var privateLockedCount by remember { mutableIntStateOf(0) }
    val privateUnlocked by app.privateUnlocked.collectAsState()
    var favsOnly by rememberSaveable { mutableStateOf(false) }

    var status by remember { mutableStateOf<String?>("Connecting to your PC…") }
    var problem by remember { mutableStateOf<String?>(null) }
    var attempt by remember { mutableIntStateOf(0) }
    var query by rememberSaveable { mutableStateOf("") }
    var kind by rememberSaveable { mutableStateOf(LibraryKind.ALL) }
    var sort by rememberSaveable { mutableStateOf(LibrarySort.NEWEST) }
    var picking by rememberSaveable { mutableStateOf(false) }
    var picked by rememberSaveable { mutableStateOf(emptyList<String>()) }
    var confirmBatchRemove by remember { mutableStateOf(false) }
    val withGallery = rememberGalleryAccess()

    val currentItems = when (activeTab) {
        LibraryTab.CUBICULUM -> cubiculumItems
        LibraryTab.PHONE -> phoneItems
        LibraryTab.RECEIVED -> null
    }
    val shown = remember(currentItems, query, kind, sort, activeTab, favsOnly) {
        LibraryView(
            query = query,
            kind = kind,
            sort = sort,
            favouritesOnly = activeTab == LibraryTab.CUBICULUM && favsOnly,
        ).of(currentItems.orEmpty())
    }
    // Only what is in sight: nothing hidden by the search is saved or removed.
    val chosen = shown.filter { it.key in picked }

    // Strip adult items immediately whenever Private is locked (manual lock or app backgrounding).
    LaunchedEffect(privateUnlocked) {
        if (!privateUnlocked) {
            cubiculumItems = cubiculumItems?.filterNot { it.adult }
        }
    }

    // Re-lock Private Cubiculum works when leaving the Library screen (but not on screen rotation
    // or while handing off to PlayerActivity, which is tracked at the app activity level).
    DisposableEffect(Unit) {
        onDispose {
            if ((context as? Activity)?.isChangingConfigurations != true) {
                app.lockPrivateGallery()
            }
        }
    }

    val confirmDeviceLock = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        if (result.resultCode == Activity.RESULT_OK) {
            app.unlockPrivateGallery()
            attempt++
        }
    }

    fun requestUnlockPrivate() {
        val km = context.getSystemService(Context.KEYGUARD_SERVICE) as? KeyguardManager
        if (km == null || !km.isDeviceSecure) {
            Toast.makeText(
                context,
                "Set a device screen lock (PIN, pattern, or biometric) in Settings to unlock Private works.",
                Toast.LENGTH_LONG,
            ).show()
            return
        }
        @Suppress("DEPRECATION")
        val intent = km.createConfirmDeviceCredentialIntent(
            "Unlock Private Gallery",
            "Confirm device lock to view private Cubiculum works",
        )
        if (intent == null) {
            Toast.makeText(
                context,
                "Device lock confirmation is unavailable on this phone.",
                Toast.LENGTH_LONG,
            ).show()
            return
        }
        confirmDeviceLock.launch(intent)
    }

    fun lockPrivateNow() {
        app.lockPrivateGallery()
        cubiculumItems = cubiculumItems?.filterNot { it.adult }
        attempt++
    }

    // Collect WorkManager save states ONCE for the entire library instead of per row.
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

    fun stopPicking() {
        picking = false
        picked = emptyList()
    }

    fun toggle(key: String) {
        picked = if (key in picked) picked - key else picked + key
    }
    BackHandler(enabled = picking, onBack = { stopPicking() })

    LaunchedEffect(attempt, config, activeTab, privateUnlocked) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            problem = null
            if (activeTab == LibraryTab.RECEIVED) {
                // That is all on the phone.
                status = null
                app.receiveNow()
                return@repeatOnLifecycle
            }
            if (currentItems == null) {
                status = "Connecting to your PC…"
            }
            if (!app.reachPc(wake = true) { status = "Waking your PC…" }) {
                status = null
                problem = "Your PC doesn't answer. Is it on, with Officina running?"
                return@repeatOnLifecycle
            }
            while (true) {
                try {
                    val cfg = app.vault.current()
                    if (activeTab == LibraryTab.CUBICULUM) {
                        val resp = app.api.cubiculumWorks(cfg, includePrivate = privateUnlocked)
                        cubiculumItems = resp.items
                        privateLockedCount = resp.privateLockedCount
                    } else {
                        phoneItems = app.api.library(cfg)
                    }
                    problem = null
                } catch (e: CancellationException) {
                    throw e
                } catch (e: ApiClient.PcException) {
                    problem = if (e.code == 404) {
                        if (activeTab == LibraryTab.CUBICULUM) {
                            "The Cubiculum gallery needs a newer Officina on your PC."
                        } else {
                            "The library needs a newer Officina on your PC."
                        }
                    } else {
                        e.message
                    }
                } catch (e: Exception) {
                    problem = "The connection to your PC was lost."
                }
                status = null
                val anyMaking = (if (activeTab == LibraryTab.CUBICULUM) cubiculumItems else phoneItems).orEmpty().any { it.state == "making" }
                delay(if (anyMaking) 1_500 else 10_000)
            }
        }
    }

    fun act(what: suspend (ServerConfig) -> Unit) {
        scope.launch {
            try {
                what(app.vault.current())
                phoneItems = app.api.library(app.vault.current())
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Toast.makeText(context, e.message ?: "That didn't work", Toast.LENGTH_LONG).show()
            }
        }
    }

    fun toggleFavourite(item: LibraryItem) {
        val workId = item.cubiculumWorkId ?: return
        val wasFav = item.favourite
        cubiculumItems = cubiculumItems?.map {
            if (it.key == item.key) it.copy(favourite = !wasFav) else it
        }
        scope.launch {
            try {
                val nowFav = app.api.toggleCubiculumFavourite(
                    cfg = app.vault.current(),
                    workId = workId,
                    includePrivate = privateUnlocked,
                )
                cubiculumItems = cubiculumItems?.map {
                    if (it.key == item.key) it.copy(favourite = nowFav) else it
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                cubiculumItems = cubiculumItems?.map {
                    if (it.key == item.key) it.copy(favourite = wasFav) else it
                }
                Toast.makeText(context, e.message ?: "Could not update favourite", Toast.LENGTH_LONG).show()
            }
        }
    }

    if (confirmBatchRemove && chosen.isNotEmpty()) {
        val count = chosen.size
        ConfirmActionDialog(
            title = if (count == 1) "REMOVE 1 ITEM?" else "REMOVE $count ITEMS?",
            message = "Remove selected items from your phone's library list? The files stay on your PC.",
            confirmLabel = "REMOVE",
            onConfirm = {
                val gone = chosen
                confirmBatchRemove = false
                stopPicking()
                act { cfg ->
                    gone.forEach { app.api.removeFromLibrary(cfg, it.key) }
                    Toast.makeText(context, "Off the list. The files stay on your PC.", Toast.LENGTH_SHORT).show()
                }
            },
            onDismiss = { confirmBatchRemove = false },
        )
    }

    Scaffold(
        containerColor = UpscalerColors.Bg,
        bottomBar = bottomBar,
        topBar = {
            UpscalerTopBar(
                title = if (picking) "${chosen.size} selected" else "Library",
                onBack = if (picking) ({ stopPicking() }) else onBack,
                navigationIcon = if (picking) Icons.Default.Close else Icons.AutoMirrored.Filled.ArrowBack,
                navigationDescription = if (picking) "Stop selecting" else "Back",
            ) {
                if (picking) {
                    val all = shown.isNotEmpty() && chosen.size == shown.size
                    CompactActionButton(
                        label = if (all) "NONE" else "ALL",
                        accent = false,
                        onClick = { picked = if (all) emptyList() else shown.map { it.key } },
                    )
                    CompactActionButton(
                        label = "SAVE",
                        accent = true,
                        enabled = chosen.any { it.isReady },
                        onClick = {
                            val ready = chosen.filter { it.isReady }
                            withGallery({
                                ready.forEach {
                                    SaveWorker.enqueue(
                                        context = context,
                                        key = it.key,
                                        name = it.name,
                                        kind = it.kind,
                                        byUser = true,
                                        includePrivate = it.adult && privateUnlocked,
                                    )
                                }
                                stopPicking()
                            }, {})
                        },
                    )
                    if (activeTab == LibraryTab.PHONE) {
                        CompactActionButton(
                            label = "REMOVE",
                            accent = false,
                            enabled = chosen.isNotEmpty(),
                            onClick = { confirmBatchRemove = true },
                        )
                    }
                } else if (!currentItems.isNullOrEmpty()) {
                    CompactActionButton(label = "SELECT", accent = false, onClick = { picking = true })
                }
            }
        },
    ) { pad ->
        LazyColumn(
            modifier = Modifier
                .fillMaxSize()
                .padding(pad),
            contentPadding = PaddingValues(12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            if (hasCubiculum || canReceive) {
                item(key = "tabs") {
                    Segments(
                        all = listOfNotNull(
                            LibraryTab.PHONE to if (canReceive) "FINISHED" else "SENT BY PHONE",
                            (LibraryTab.RECEIVED to "FROM PC").takeIf { canReceive },
                            (LibraryTab.CUBICULUM to "CUBICULUM").takeIf { hasCubiculum },
                        ),
                        selected = activeTab,
                        modifier = Modifier.fillMaxWidth(),
                        onSelect = { selected ->
                            if (selected != tab) {
                                stopPicking()
                                tab = selected
                            }
                        },
                    )
                }
            }
            if (activeTab == LibraryTab.RECEIVED) receivedItems(app, received, withGallery)
            status?.let { text ->
                item(key = "status") {
                    Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(Modifier.size(16.dp), color = UpscalerColors.Accent, strokeWidth = 2.dp)
                        Text(text, color = UpscalerColors.Weak, fontSize = 13.sp)
                    }
                }
            }
            problem?.let { text ->
                item(key = "problem") {
                    UpscalerCard {
                        Text(text, color = UpscalerColors.Text, fontSize = 13.sp)
                        CompactActionButton(label = "TRY AGAIN", accent = true, onClick = { attempt++ })
                    }
                }
            }
            if (activeTab == LibraryTab.CUBICULUM && (privateLockedCount > 0 || privateUnlocked)) {
                item(key = "private-bar") {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        if (!privateUnlocked && privateLockedCount > 0) {
                            CompactActionButton(
                                label = "🔒 PRIVATE [$privateLockedCount]",
                                accent = false,
                                onClick = { requestUnlockPrivate() },
                            )
                        } else if (privateUnlocked) {
                            Row(
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                StatusTag(text = "PRIVATE UNLOCKED", color = UpscalerColors.Warn, dot = true)
                                CompactActionButton(
                                    label = "LOCK",
                                    accent = false,
                                    onClick = { lockPrivateNow() },
                                )
                            }
                        }
                    }
                }
            }
            if (!currentItems.isNullOrEmpty()) {
                item(key = "find") {
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        SearchField(
                            value = query,
                            placeholder = if (activeTab == LibraryTab.CUBICULUM) "Search by name, prompt, or model" else "Search by name",
                            onChange = { query = it },
                        )
                        Row(
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            ChoiceButton(
                                text = "SHOW · ${kind.label.uppercase()}",
                                all = LibraryKind.entries,
                                chosen = kind,
                                label = LibraryKind::label,
                                usual = kind == LibraryKind.ALL,
                                modifier = Modifier.weight(1f),
                            ) { kind = it }
                            ChoiceButton(
                                text = "SORT · ${sort.label.uppercase()}",
                                all = LibrarySort.entries,
                                chosen = sort,
                                label = LibrarySort::label,
                                usual = sort == LibrarySort.NEWEST,
                                modifier = Modifier.weight(1f),
                            ) { sort = it }
                            if (activeTab == LibraryTab.CUBICULUM) {
                                Box(
                                    modifier = Modifier
                                        .heightIn(min = 40.dp)
                                        .clip(UpscalerRadii.Sharp)
                                        .background(if (favsOnly) UpscalerColors.Accent else UpscalerColors.Bg)
                                        .border(
                                            1.dp,
                                            if (favsOnly) UpscalerColors.Accent else UpscalerColors.Border,
                                            UpscalerRadii.Sharp,
                                        )
                                        .clickable(role = Role.Checkbox) {
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                            favsOnly = !favsOnly
                                        }
                                        .padding(horizontal = 10.dp),
                                    contentAlignment = Alignment.Center,
                                ) {
                                    Text(
                                        text = "★ FAVS",
                                        color = if (favsOnly) UpscalerColors.OnAccent else UpscalerColors.Weak,
                                        fontFamily = FontFamily.Monospace,
                                        fontWeight = if (favsOnly) FontWeight.Bold else FontWeight.Medium,
                                        fontSize = 11.sp,
                                    )
                                }
                            }
                        }
                    }
                }
                if (shown.isEmpty()) {
                    item(key = "none") {
                        Text(
                            text = if (activeTab == LibraryTab.CUBICULUM && favsOnly) {
                                "No favourited works match."
                            } else {
                                "Nothing here matches."
                            },
                            color = UpscalerColors.Weak,
                            fontSize = 13.sp,
                            textAlign = TextAlign.Center,
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(28.dp),
                        )
                    }
                }
            }
            if (currentItems?.isEmpty() == true && problem == null) {
                item(key = "empty") {
                    Text(
                        text = if (activeTab == LibraryTab.CUBICULUM) {
                            if (!privateUnlocked && privateLockedCount > 0) {
                                "Only private Cubiculum works are on your PC. Tap PRIVATE above to unlock them."
                            } else {
                                "No Cubiculum works on your PC yet."
                            }
                        } else {
                            "Nothing here yet. What you send from this phone appears here once your PC has finished it."
                        },
                        color = UpscalerColors.Weak,
                        fontSize = 13.sp,
                        textAlign = TextAlign.Center,
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(28.dp),
                    )
                }
            }
            items(shown, key = { it.key }) { item ->
                val isCubiculum = item.isCubiculum
                val allowPrivate = item.adult && privateUnlocked
                LibraryRow(
                    item = item,
                    picked = if (picking) item.key in picked else null,
                    saveState = saveStates[item.key],
                    onPick = {
                        picking = true
                        toggle(item.key)
                    },
                    thumbnail = { modifier ->
                        val thumbModel: Any = if (item.adult) {
                            ImageRequest.Builder(context)
                                .data(app.api.libraryThumbUrl(config, item.key))
                                .diskCachePolicy(CachePolicy.DISABLED)
                                .memoryCacheKey("cub:private:${item.key}")
                                .build()
                        } else {
                            app.api.libraryThumbUrl(config, item.key)
                        }
                        AsyncImage(
                            model = thumbModel,
                            contentDescription = null,
                            contentScale = ContentScale.Crop,
                            modifier = modifier,
                        )
                    },
                    onPlay = {
                        if (privateUnlocked) {
                            app.suppressNextStopLock.set(true)
                        }
                        context.startActivity(
                            PlayerActivity.intent(
                                context = context,
                                key = item.key,
                                name = item.name,
                                kind = item.kind,
                                includePrivate = allowPrivate,
                                hasSource = item.hasSource,
                            )
                        )
                    },
                    onCompare = if (item.isImage && item.isReady && item.hasSource) {
                        {
                            if (privateUnlocked) {
                                app.suppressNextStopLock.set(true)
                            }
                            context.startActivity(
                                PlayerActivity.intent(
                                    context = context,
                                    key = item.key,
                                    name = item.name,
                                    kind = item.kind,
                                    includePrivate = allowPrivate,
                                    hasSource = true,
                                    startCompare = true,
                                )
                            )
                        }
                    } else {
                        null
                    },
                    onSave = {
                        withGallery({
                            SaveWorker.enqueue(
                                context = context,
                                key = item.key,
                                name = item.name,
                                kind = item.kind,
                                byUser = true,
                                includePrivate = allowPrivate,
                            )
                        }, {})
                    },
                    onShare = { progress -> share(app, context, item, allowPrivate, progress) },
                    onCopy = if (isCubiculum) null else { preset -> act { app.api.makeCopy(it, item.key, preset) } },
                    onRemove = if (isCubiculum) null else {
                        {
                            act {
                                app.api.removeFromLibrary(it, item.key)
                                if (item.isReady) Toast.makeText(context, "Off the list. The file stays on your PC.", Toast.LENGTH_SHORT).show()
                            }
                        }
                    },
                    onToggleFavourite = if (isCubiculum) { { toggleFavourite(item) } } else null,
                )
            }
            if (!hasBottomBar) {
                item(key = "end") { Box(Modifier.navigationBarsPadding()) }
            }
        }
    }
}

/** Fetches the file into the app's cache and hands it to another app. */
private suspend fun share(
    app: UpscalerApp,
    context: Context,
    item: LibraryItem,
    includePrivate: Boolean,
    onProgress: (Float) -> Unit,
) {
    val file = fetchFinished(
        app = app,
        key = item.key,
        name = item.name,
        bytes = item.bytes,
        includePrivate = includePrivate,
    ) { done, total -> if (total > 0) onProgress(done.toFloat() / total) }
    val uri = FileProvider.getUriForFile(context, "${context.packageName}.files", file)
    val send = Intent(Intent.ACTION_SEND)
        .setType(GallerySaver.guessMime(item.name, item.isImage))
        .putExtra(Intent.EXTRA_STREAM, uri)
        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    if (includePrivate || app.privateGalleryUnlocked.get()) {
        app.suppressNextStopLock.set(true)
    }
    context.startActivity(Intent.createChooser(send, null))
}

@OptIn(ExperimentalLayoutApi::class, ExperimentalFoundationApi::class)
@Composable
private fun LibraryRow(
    item: LibraryItem,
    /** Null unless items are being selected. */
    picked: Boolean?,
    saveState: WorkInfo.State?,
    onPick: () -> Unit,
    thumbnail: @Composable (Modifier) -> Unit,
    onPlay: () -> Unit,
    onCompare: (() -> Unit)?,
    onSave: () -> Unit,
    onShare: suspend (onProgress: (Float) -> Unit) -> Unit,
    onCopy: ((CopyPreset) -> Unit)?,
    onRemove: (() -> Unit)?,
    onToggleFavourite: (() -> Unit)?,
) {
    val context = LocalContext.current
    val haptic = LocalHapticFeedback.current
    val scope = rememberCoroutineScope()
    var sharing by remember { mutableStateOf<Float?>(null) }
    var copyMenu by remember { mutableStateOf(false) }

    Surface(
        shape = UpscalerRadii.Sharp,
        color = UpscalerColors.Panel,
        border = BorderStroke(1.dp, if (picked == true) UpscalerColors.Accent else UpscalerColors.Border),
        modifier = if (picked == null) {
            Modifier.combinedClickable(
                onLongClickLabel = "Select",
                onLongClick = {
                    haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                    onPick()
                },
                onClick = {},
            )
        } else {
            Modifier.toggleable(value = picked, role = Role.Checkbox, onValueChange = { onPick() })
        },
    ) {
        Column(
            Modifier
                .fillMaxWidth()
                .padding(10.dp),
            verticalArrangement = Arrangement.spacedBy(9.dp),
        ) {
            Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                Box(
                    Modifier
                        .size(width = 80.dp, height = 48.dp)
                        .clip(UpscalerRadii.Sharp)
                        .background(UpscalerColors.SurfaceAlt)
                        .border(1.dp, UpscalerColors.Divider, UpscalerRadii.Sharp)
                        .then(
                            if (picked != null) {
                                Modifier
                            } else {
                                Modifier.combinedClickable(
                                    onClickLabel = "Play",
                                    onLongClickLabel = "Select",
                                    onLongClick = {
                                        haptic.performHapticFeedback(HapticFeedbackType.LongPress)
                                        onPick()
                                    },
                                    onClick = { if (item.isReady) onPlay() },
                                )
                            }
                        ),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        painter = painterResource(if (item.isImage) R.drawable.ic_photo_library else R.drawable.ic_movie),
                        contentDescription = null, tint = UpscalerColors.Weak, modifier = Modifier.size(18.dp),
                    )
                    if (item.isReady) thumbnail(Modifier.fillMaxSize())
                    if (picked == true) {
                        Box(
                            Modifier
                                .fillMaxSize()
                                .background(UpscalerColors.Accent.copy(alpha = 0.6f)),
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(Icons.Default.Check, contentDescription = null, tint = UpscalerColors.OnAccent, modifier = Modifier.size(24.dp))
                        }
                    }
                }
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = item.name,
                            color = UpscalerColors.Text,
                            fontWeight = FontWeight.Medium,
                            fontSize = 13.sp,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        if (item.adult) {
                            StatusTag(text = "PRIVATE", color = UpscalerColors.Warn)
                        }
                        if (onToggleFavourite != null && picked == null) {
                            Box(
                                modifier = Modifier
                                    .size(40.dp)
                                    .clip(UpscalerRadii.Sharp)
                                    .background(if (item.favourite) UpscalerColors.AccentSoft else UpscalerColors.SurfaceAlt)
                                    .border(
                                        1.dp,
                                        if (item.favourite) UpscalerColors.Accent else UpscalerColors.Border,
                                        UpscalerRadii.Sharp,
                                    )
                                    .clickable(
                                        role = Role.Button,
                                        onClickLabel = if (item.favourite) "Unfavourite" else "Favourite",
                                        onClick = {
                                            haptic.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                            onToggleFavourite()
                                        },
                                    ),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = if (item.favourite) "★" else "☆",
                                    color = if (item.favourite) UpscalerColors.Accent else UpscalerColors.Weak,
                                    fontSize = 16.sp,
                                    fontWeight = FontWeight.Bold,
                                )
                            }
                        }
                    }
                    if (item.prompt.isNotBlank()) {
                        Text(
                            text = item.prompt,
                            color = UpscalerColors.Weak,
                            fontSize = 11.sp,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    val facts = buildList {
                        CopyPreset.entries.firstOrNull { it.wire == item.preset }?.let { add("Small copy") }
                        if (item.model.isNotBlank()) add(item.model)
                        if (item.task.isNotBlank()) add(item.task.uppercase())
                        if (item.width != null && item.height != null) add("${item.width}×${item.height}")
                        item.seconds?.let { add(Formatters.duration(it.toLong())) }
                        item.bytes?.let { add(Formatters.bytes(it)) }
                    }
                    Text(facts.joinToString(" · "), color = UpscalerColors.Weak, fontFamily = FontFamily.Monospace, fontSize = 10.sp)
                }
            }
            if (item.state == "making") {
                Text("Making the copy…", color = UpscalerColors.Weak, fontSize = 12.sp)
                UpscalerProgressBar(item.fraction)
            }
            item.error?.let { Text("No copy was made: $it", color = UpscalerColors.Bad, fontSize = 12.sp) }
            sharing?.let { UpscalerProgressBar(it) }
            if (picked == null) FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                if (item.isReady) {
                    CompactActionButton(label = if (item.isImage) "VIEW" else "PLAY", accent = true, onClick = onPlay)
                    if (onCompare != null) {
                        CompactActionButton(label = "COMPARE", accent = false, onClick = onCompare)
                    }
                    CompactActionButton(
                        label = when (saveState) {
                            WorkInfo.State.RUNNING, WorkInfo.State.ENQUEUED -> "SAVING…"
                            WorkInfo.State.SUCCEEDED -> "SAVED"
                            else -> "SAVE"
                        },
                        accent = false,
                        enabled = saveState != WorkInfo.State.RUNNING && saveState != WorkInfo.State.ENQUEUED,
                        onClick = onSave,
                    )
                    CompactActionButton(
                        label = if (sharing != null) "GETTING IT…" else "SHARE",
                        accent = false,
                        enabled = sharing == null,
                        onClick = {
                            scope.launch {
                                sharing = 0f
                                try {
                                    onShare { sharing = it }
                                } catch (e: CancellationException) {
                                    throw e
                                } catch (e: Exception) {
                                    Toast.makeText(context, e.message ?: "The file didn't arrive", Toast.LENGTH_LONG).show()
                                } finally {
                                    sharing = null
                                }
                            }
                        },
                    )
                    if (onCopy != null && item.copyOf == null) {
                        Box {
                            CompactActionButton(label = "SMALL COPY", accent = false, onClick = { copyMenu = true })
                            DropdownMenu(expanded = copyMenu, onDismissRequest = { copyMenu = false }, containerColor = UpscalerColors.SurfaceAlt) {
                                CopyPreset.entries.forEach { preset ->
                                    DropdownMenuItem(
                                        text = { Text(preset.label, color = UpscalerColors.Text, fontSize = 13.sp) },
                                        onClick = {
                                            copyMenu = false
                                            onCopy(preset)
                                        },
                                    )
                                }
                            }
                        }
                    }
                }
                if (onRemove != null) {
                    CompactActionButton(label = if (item.state == "making") "CANCEL" else "REMOVE", accent = false, onClick = onRemove)
                }
            }
        }
    }
}

@Composable
private fun SearchField(value: String, placeholder: String, onChange: (String) -> Unit) {
    val focus = LocalFocusManager.current
    OutlinedTextField(
        value = value,
        onValueChange = onChange,
        modifier = Modifier.fillMaxWidth(),
        placeholder = { Text(placeholder, color = UpscalerColors.Weak, fontSize = 13.sp) },
        leadingIcon = { Icon(Icons.Default.Search, contentDescription = null, tint = UpscalerColors.Weak, modifier = Modifier.size(18.dp)) },
        trailingIcon = if (value.isEmpty()) {
            null
        } else {
            { IconButton(onClick = { onChange("") }) { Icon(Icons.Default.Close, contentDescription = "Clear search", tint = UpscalerColors.Weak) } }
        },
        singleLine = true,
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, imeAction = ImeAction.Search),
        keyboardActions = KeyboardActions(onSearch = { focus.clearFocus() }),
        textStyle = TextStyle(fontSize = 13.sp),
        shape = UpscalerRadii.Sharp,
        colors = upscalerTextFieldColors(),
    )
}
