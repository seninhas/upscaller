package com.upscaler.companion.ui

import android.content.Context
import android.content.Intent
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
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Movie
import androidx.compose.material.icons.filled.PhotoLibrary
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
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
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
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
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.work.GallerySaver
import com.upscaler.companion.work.SaveWorker
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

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
                    Row(Modifier.fillMaxWidth().height(54.dp), verticalAlignment = Alignment.CenterVertically) {
                        IconButton(onClick = onBack) {
                            Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "Back", tint = UpscalerColors.Text)
                        }
                        Text("Library", color = UpscalerColors.Text, fontWeight = FontWeight.Bold, fontSize = 16.sp)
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
            val shown = items
            if (shown != null && shown.isEmpty() && problem == null) {
                item(key = "empty") {
                    Text(
                        "Nothing here yet. What you send from this phone appears here once your PC has finished it.",
                        color = UpscalerColors.Weak, fontSize = 13.sp, textAlign = TextAlign.Center,
                        modifier = Modifier.fillMaxWidth().padding(28.dp),
                    )
                }
            }
            items(shown.orEmpty(), key = { it.key }) { item ->
                LibraryRow(
                    item = item,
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
    val file = withContext(Dispatchers.IO) {
        val root = File(context.cacheDir, "shared").apply { mkdirs() }
        // What was shared before has long been taken by the other app.
        root.listFiles()?.filter { it.lastModified() < System.currentTimeMillis() - 3_600_000 }?.forEach { it.deleteRecursively() }
        val target = File(File(root, item.key).apply { mkdirs() }, item.name.replace(Regex("[\\\\/:*?\"<>|]"), "_"))
        if (target.length() != item.bytes) {
            target.outputStream().use { out ->
                app.api.downloadFromLibrary(app.vault.current(), item.key, out) { done, total -> if (total > 0) onProgress(done.toFloat() / total) }
            }
        }
        target
    }
    val uri = FileProvider.getUriForFile(context, "${context.packageName}.files", file)
    val send = Intent(Intent.ACTION_SEND)
        .setType(GallerySaver.guessMime(item.name, item.isImage))
        .putExtra(Intent.EXTRA_STREAM, uri)
        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    context.startActivity(Intent.createChooser(send, null))
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun LibraryRow(
    item: LibraryItem,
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
    val saves by remember(item.key) { WorkManager.getInstance(context).getWorkInfosForUniqueWorkFlow("upscaler_save_${item.key}") }
        .collectAsState(initial = emptyList())
    val save = saves.lastOrNull()?.state

    Surface(shape = UpscalerRadii.Sharp, color = UpscalerColors.Panel, border = BorderStroke(1.dp, UpscalerColors.Border)) {
        Column(Modifier.fillMaxWidth().padding(10.dp), verticalArrangement = Arrangement.spacedBy(9.dp)) {
            Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                Box(
                    Modifier.size(width = 80.dp, height = 48.dp).clip(UpscalerRadii.Sharp).background(UpscalerColors.SurfaceAlt)
                        .border(1.dp, UpscalerColors.Divider, UpscalerRadii.Sharp)
                        .clickable(enabled = item.isReady, onClickLabel = "Play", onClick = onPlay),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        if (item.isImage) Icons.Default.PhotoLibrary else Icons.Default.Movie,
                        contentDescription = null, tint = UpscalerColors.Weak, modifier = Modifier.size(18.dp),
                    )
                    if (item.isReady) thumbnail(Modifier.fillMaxSize())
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
            FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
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
                        onClick = { SaveWorker.enqueue(context, item.key, item.name, item.kind) },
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
private fun Bar(fraction: Float?) {
    val modifier = Modifier.fillMaxWidth().height(3.dp)
    if (fraction == null) {
        LinearProgressIndicator(modifier, color = UpscalerColors.Accent, trackColor = UpscalerColors.Divider)
    } else {
        LinearProgressIndicator({ fraction.coerceIn(0f, 1f) }, modifier, color = UpscalerColors.Accent, trackColor = UpscalerColors.Divider, gapSize = 0.dp, drawStopIndicator = {})
    }
}
