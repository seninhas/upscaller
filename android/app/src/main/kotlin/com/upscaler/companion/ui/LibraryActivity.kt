package com.upscaler.companion.ui

import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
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
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Movie
import androidx.compose.material.icons.filled.PhotoLibrary
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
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
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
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
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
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

/** What this phone sent and the PC has finished: play, save, share or make it smaller. */
class LibraryActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            UpscalerTheme { LibraryScreen(application as UpscalerApp, onBack = ::finish) }
        }
    }
}

@Composable
private fun LibraryScreen(app: UpscalerApp, onBack: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val config by app.vault.config.collectAsState()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val imageLoader = remember(config.token) { rememberAuthedImageLoader(context, config) }
    var items by remember { mutableStateOf<List<LibraryItem>?>(null) }
    var status by remember { mutableStateOf<String?>("Connecting to your PC…") }
    var problem by remember { mutableStateOf<String?>(null) }
    var attempt by remember { mutableIntStateOf(0) }
    var query by rememberSaveable { mutableStateOf("") }
    var kind by rememberSaveable { mutableStateOf(LibraryKind.ALL) }
    var sort by rememberSaveable { mutableStateOf(LibrarySort.NEWEST) }
    var picking by rememberSaveable { mutableStateOf(false) }
    var picked by rememberSaveable { mutableStateOf(emptyList<String>()) }
    val withGallery = rememberGalleryAccess()
    val shown = remember(items, query, kind, sort) { LibraryView(query, kind, sort).of(items.orEmpty()) }
    // Only what is in sight: nothing hidden by the search is saved or removed.
    val chosen = shown.filter { it.key in picked }

    fun stopPicking() {
        picking = false
        picked = emptyList()
    }

    fun toggle(key: String) {
        picked = if (key in picked) picked - key else picked + key
    }
    BackHandler(enabled = picking, onBack = ::stopPicking)

    LaunchedEffect(attempt, config) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            problem = null
            status = "Connecting to your PC…"
            if (!app.reachPc(wake = true) { status = "Waking your PC…" }) {
                status = null
                problem = "Your PC doesn't answer. Is it on, with Upscaler running?"
                return@repeatOnLifecycle
            }
            while (true) {
                try {
                    items = app.api.library(app.vault.current())
                    problem = null
                } catch (e: CancellationException) {
                    throw e
                } catch (e: ApiClient.PcException) {
                    problem = if (e.code == 404) "The library needs a newer Upscaler on your PC." else e.message
                } catch (e: Exception) {
                    problem = "The connection to your PC was lost."
                }
                status = null
                delay(if (items.orEmpty().any { it.state == "making" }) 1_500 else 10_000)
            }
        }
    }

    fun act(what: suspend (ServerConfig) -> Unit) {
        scope.launch {
            try {
                what(app.vault.current())
                items = app.api.library(app.vault.current())
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                Toast.makeText(context, e.message ?: "That didn't work", Toast.LENGTH_LONG).show()
            }
        }
    }

    Scaffold(
        containerColor = UpscalerColors.Bg,
        topBar = {
            Surface(color = UpscalerColors.Panel) {
                Column(Modifier.fillMaxWidth().statusBarsPadding()) {
                    Row(
                        Modifier.fillMaxWidth().height(54.dp).padding(end = 12.dp),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        IconButton(onClick = if (picking) ::stopPicking else onBack) {
                            if (picking) {
                                Icon(Icons.Default.Close, contentDescription = "Stop selecting", tint = UpscalerColors.Text)
                            } else {
                                Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "Back", tint = UpscalerColors.Text)
                            }
                        }
                        Text(
                            if (picking) "${chosen.size} selected" else "Library",
                            color = UpscalerColors.Text, fontWeight = FontWeight.Bold, fontSize = 16.sp, maxLines = 1,
                            modifier = Modifier.weight(1f),
                        )
                        if (picking) {
                            val all = shown.isNotEmpty() && chosen.size == shown.size
                            CompactActionButton(label = if (all) "NONE" else "ALL", accent = false, onClick = { picked = if (all) emptyList() else shown.map { it.key } })
                            CompactActionButton(label = "SAVE", accent = true, enabled = chosen.any { it.isReady }, onClick = {
                                val ready = chosen.filter { it.isReady }
                                withGallery({
                                    ready.forEach { SaveWorker.enqueue(context, it.key, it.name, it.kind) }
                                    stopPicking()
                                }, {})
                            })
                            CompactActionButton(label = "REMOVE", accent = false, enabled = chosen.isNotEmpty(), onClick = {
                                val gone = chosen
                                stopPicking()
                                act { cfg ->
                                    gone.forEach { app.api.removeFromLibrary(cfg, it.key) }
                                    Toast.makeText(context, "Off the list. The files stay on your PC.", Toast.LENGTH_SHORT).show()
                                }
                            })
                        } else if (!items.isNullOrEmpty()) {
                            CompactActionButton(label = "SELECT", accent = false, onClick = { picking = true })
                        }
                    }
                    HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
                }
            }
        },
    ) { pad ->
        LazyColumn(
            modifier = Modifier.fillMaxSize().padding(pad),
            contentPadding = PaddingValues(12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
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
            if (!items.isNullOrEmpty()) {
                item(key = "find") {
                    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        SearchField(query, onChange = { query = it })
                        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                            ChoiceButton("SHOW · ${kind.label.uppercase()}", LibraryKind.entries, kind, LibraryKind::label, kind == LibraryKind.ALL, Modifier.weight(1f)) { kind = it }
                            ChoiceButton("SORT · ${sort.label.uppercase()}", LibrarySort.entries, sort, LibrarySort::label, sort == LibrarySort.NEWEST, Modifier.weight(1f)) { sort = it }
                        }
                    }
                }
                if (shown.isEmpty()) {
                    item(key = "none") {
                        Text(
                            "Nothing here matches.",
                            color = UpscalerColors.Weak, fontSize = 13.sp, textAlign = TextAlign.Center,
                            modifier = Modifier.fillMaxWidth().padding(28.dp),
                        )
                    }
                }
            }
            if (items?.isEmpty() == true && problem == null) {
                item(key = "empty") {
                    Text(
                        "Nothing here yet. What you send from this phone appears here once your PC has finished it.",
                        color = UpscalerColors.Weak, fontSize = 13.sp, textAlign = TextAlign.Center,
                        modifier = Modifier.fillMaxWidth().padding(28.dp),
                    )
                }
            }
            items(shown, key = { it.key }) { item ->
                LibraryRow(
                    item = item,
                    picked = if (picking) item.key in picked else null,
                    onPick = {
                        picking = true
                        toggle(item.key)
                    },
                    thumbnail = { modifier ->
                        AsyncImage(
                            model = app.api.libraryUrl(config, item.key, "thumbnail"),
                            imageLoader = imageLoader,
                            contentDescription = null,
                            contentScale = ContentScale.Crop,
                            modifier = modifier,
                        )
                    },
                    onPlay = { context.startActivity(PlayerActivity.intent(context, item.key, item.name, item.kind)) },
                    onShare = { progress -> share(app, context, item, progress) },
                    onCopy = { preset -> act { app.api.makeCopy(it, item.key, preset) } },
                    onRemove = {
                        act {
                            app.api.removeFromLibrary(it, item.key)
                            if (item.isReady) Toast.makeText(context, "Off the list. The file stays on your PC.", Toast.LENGTH_SHORT).show()
                        }
                    },
                )
            }
            item(key = "end") { Box(Modifier.navigationBarsPadding()) }
        }
    }
}

/** Fetches the file into the app's cache and hands it to another app. */
private suspend fun share(app: UpscalerApp, context: Context, item: LibraryItem, onProgress: (Float) -> Unit) {
    val file = fetchFinished(app, item.key, item.name, item.bytes) { done, total -> if (total > 0) onProgress(done.toFloat() / total) }
    val uri = FileProvider.getUriForFile(context, "${context.packageName}.files", file)
    val send = Intent(Intent.ACTION_SEND)
        .setType(GallerySaver.guessMime(item.name, item.isImage))
        .putExtra(Intent.EXTRA_STREAM, uri)
        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    context.startActivity(Intent.createChooser(send, null))
}

@OptIn(ExperimentalLayoutApi::class, ExperimentalFoundationApi::class)
@Composable
private fun LibraryRow(
    item: LibraryItem,
    /** Null unless items are being selected. */
    picked: Boolean?,
    onPick: () -> Unit,
    thumbnail: @Composable (Modifier) -> Unit,
    onPlay: () -> Unit,
    onShare: suspend (onProgress: (Float) -> Unit) -> Unit,
    onCopy: (CopyPreset) -> Unit,
    onRemove: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var sharing by remember { mutableStateOf<Float?>(null) }
    var copyMenu by remember { mutableStateOf(false) }
    val withGallery = rememberGalleryAccess()
    val saves by remember(item.key) { WorkManager.getInstance(context).getWorkInfosForUniqueWorkFlow("upscaler_save_${item.key}") }
        .collectAsState(initial = emptyList())
    val save = saves.lastOrNull()?.state

    Surface(
        shape = UpscalerRadii.Sharp,
        color = UpscalerColors.Panel,
        border = BorderStroke(1.dp, if (picked == true) UpscalerColors.Accent else UpscalerColors.Border),
        modifier = if (picked == null) {
            Modifier.combinedClickable(onLongClickLabel = "Select", onLongClick = onPick, onClick = {})
        } else {
            Modifier.toggleable(value = picked, role = Role.Checkbox, onValueChange = { onPick() })
        },
    ) {
        Column(Modifier.fillMaxWidth().padding(10.dp), verticalArrangement = Arrangement.spacedBy(9.dp)) {
            Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                Box(
                    Modifier.size(width = 80.dp, height = 48.dp).clip(UpscalerRadii.Sharp).background(UpscalerColors.SurfaceAlt)
                        .border(1.dp, UpscalerColors.Divider, UpscalerRadii.Sharp)
                        .then(
                            if (picked != null) {
                                Modifier
                            } else {
                                Modifier.combinedClickable(
                                    onClickLabel = "Play", onLongClickLabel = "Select",
                                    onLongClick = onPick, onClick = { if (item.isReady) onPlay() },
                                )
                            }
                        ),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        if (item.isImage) Icons.Default.PhotoLibrary else Icons.Default.Movie,
                        contentDescription = null, tint = UpscalerColors.Weak, modifier = Modifier.size(18.dp),
                    )
                    if (item.isReady) thumbnail(Modifier.fillMaxSize())
                    if (picked == true) {
                        Box(Modifier.fillMaxSize().background(UpscalerColors.Accent.copy(alpha = 0.6f)), contentAlignment = Alignment.Center) {
                            Icon(Icons.Default.Check, contentDescription = null, tint = UpscalerColors.OnAccent, modifier = Modifier.size(24.dp))
                        }
                    }
                }
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                    Text(item.name, color = UpscalerColors.Text, fontWeight = FontWeight.Medium, fontSize = 13.sp, maxLines = 2, overflow = TextOverflow.Ellipsis)
                    val facts = buildList {
                        CopyPreset.entries.firstOrNull { it.wire == item.preset }?.let { add("Small copy") }
                        if (item.width != null && item.height != null) add("${item.width}×${item.height}")
                        item.seconds?.let { add(Formatters.duration(it.toLong())) }
                        item.bytes?.let { add(Formatters.bytes(it)) }
                    }
                    Text(facts.joinToString(" · "), color = UpscalerColors.Weak, fontFamily = FontFamily.Monospace, fontSize = 10.sp)
                }
            }
            if (item.state == "making") {
                Text("Making the copy…", color = UpscalerColors.Weak, fontSize = 12.sp)
                Bar(item.fraction)
            }
            item.error?.let { Text("No copy was made: $it", color = UpscalerColors.Bad, fontSize = 12.sp) }
            sharing?.let { Bar(it) }
            if (picked == null) FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                if (item.isReady) {
                    CompactActionButton(label = if (item.isImage) "VIEW" else "PLAY", accent = true, onClick = onPlay)
                    CompactActionButton(
                        label = when (save) {
                            WorkInfo.State.RUNNING, WorkInfo.State.ENQUEUED -> "SAVING…"
                            WorkInfo.State.SUCCEEDED -> "SAVED"
                            else -> "SAVE"
                        },
                        accent = false,
                        enabled = save != WorkInfo.State.RUNNING && save != WorkInfo.State.ENQUEUED,
                        onClick = { withGallery({ SaveWorker.enqueue(context, item.key, item.name, item.kind) }, {}) },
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
                    if (item.copyOf == null) {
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
                CompactActionButton(label = if (item.state == "making") "CANCEL" else "REMOVE", accent = false, onClick = onRemove)
            }
        }
    }
}

@Composable
private fun SearchField(value: String, onChange: (String) -> Unit) {
    val focus = LocalFocusManager.current
    OutlinedTextField(
        value = value,
        onValueChange = onChange,
        modifier = Modifier.fillMaxWidth(),
        placeholder = { Text("Search by name", color = UpscalerColors.Weak, fontSize = 13.sp) },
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
        colors = OutlinedTextFieldDefaults.colors(
            focusedBorderColor = UpscalerColors.Accent, unfocusedBorderColor = UpscalerColors.Border,
            focusedContainerColor = UpscalerColors.Bg, unfocusedContainerColor = UpscalerColors.Bg,
            focusedTextColor = UpscalerColors.Text, unfocusedTextColor = UpscalerColors.Text,
            cursorColor = UpscalerColors.Accent,
        ),
    )
}

@Composable
private fun Bar(fraction: Float?) {
    val modifier = Modifier.fillMaxWidth().height(3.dp)
    if (fraction == null) {
        LinearProgressIndicator(modifier, color = UpscalerColors.Accent, trackColor = UpscalerColors.Divider)
    } else {
        LinearProgressIndicator({ fraction.coerceIn(0f, 1f) }, modifier, color = UpscalerColors.Accent, trackColor = UpscalerColors.Divider, gapSize = 0.dp, drawStopIndicator = {})
    }
}
