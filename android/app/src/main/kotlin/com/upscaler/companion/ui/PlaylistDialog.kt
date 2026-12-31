package com.upscaler.companion.ui

import android.widget.Toast
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CheckboxDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import com.upscaler.companion.data.Follow
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.LinkRules
import com.upscaler.companion.data.Playlist
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch

/** Whether [urls] is one playlist or channel link that the paired PC can list. */
fun canChoose(urls: List<String>, features: Set<String>): Boolean =
    AppPrefs.PLAYLIST in features && urls.size == 1 && LinkRules.isCollection(urls.first())

/**
 * Choose videos from the playlist or channel at [url], or follow it; or [pictures] from the page
 * there. [onDone] when something was sent.
 */
@Composable
fun PlaylistDialog(app: UpscalerApp, url: String, startMode: IngestMode, onClose: () -> Unit, onDone: () -> Unit, pictures: Boolean = false) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val cfg by app.vault.config.collectAsState()
    val features by app.prefs.features.collectAsState()
    var mode by rememberSaveable(url) { mutableStateOf(startMode) }
    var list by remember { mutableStateOf<Playlist?>(null) }
    var tickedList by rememberSaveable(url) { mutableStateOf(emptyList<Int>()) }
    val ticked = remember(tickedList) { tickedList.toSet() }
    var error by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }

    LaunchedEffect(url, cfg.lanHost, cfg.tailscaleHost, cfg.port, cfg.token, cfg.spkiSha256) {
        try {
            app.router.resolve(cfg)
            list = app.api.playlist(app.vault.current(), url)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            error = e.message ?: "Your PC couldn't read the list"
        }
    }

    fun send(urls: List<String>) {
        busy = true
        scope.launch {
            app.queueLinks(urls, mode)
            val what = if (pictures) "picture" else "video"
            Toast.makeText(context, if (urls.size == 1) "Sent 1 $what" else "Sent ${urls.size} ${what}s", Toast.LENGTH_SHORT).show()
            onDone()
        }
    }

    fun follow() {
        busy = true
        error = null
        scope.launch {
            try {
                val f = app.api.follow(app.vault.current(), url, mode, app.prefs.wishFor(mode))
                Toast.makeText(context, "Following ${f.title}", Toast.LENGTH_SHORT).show()
                onDone()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                error = e.message ?: "Couldn't follow it"
                busy = false
            }
        }
    }

    Dialog(onDismissRequest = { if (!busy) onClose() }) {
        Surface(shape = UpscalerRadii.Sharp, color = UpscalerColors.Panel, border = BorderStroke(1.dp, UpscalerColors.Border)) {
            Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                SectionHeader(if (pictures) "PICTURES" else if (LinkRules.isChannel(url)) "CHANNEL" else "PLAYLIST")
                Text(
                    text = list?.title?.takeIf { it.isNotBlank() } ?: url,
                    color = UpscalerColors.Text,
                    fontWeight = FontWeight.SemiBold,
                    fontSize = 15.sp,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
                if (!pictures && LinkRules.namesOneVideo(url)) {
                    CompactActionButton(label = "JUST THIS VIDEO", accent = true, enabled = !busy) { send(listOf(url)) }
                }
                val entries = list?.entries
                when {
                    entries == null && error == null -> Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(strokeWidth = 2.dp, color = UpscalerColors.Accent, modifier = Modifier.size(18.dp))
                        Text(if (pictures) "Your PC is looking for pictures…" else "Your PC is reading the list…", color = UpscalerColors.Weak, fontSize = 13.sp)
                    }
                    entries != null && entries.isEmpty() -> Text(if (pictures) "There are no pictures on this page." else "There are no videos in it.", color = UpscalerColors.Weak, fontSize = 13.sp)
                    entries != null -> {
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                            CompactActionButton(label = "ALL", accent = false, enabled = !busy) {
                                tickedList = entries.indices.filterNot { entries[it].live }
                            }
                            CompactActionButton(label = "NONE", accent = false, enabled = !busy) { tickedList = emptyList() }
                            Text(
                                "${ticked.size} OF ${entries.size}",
                                color = UpscalerColors.Weak,
                                fontFamily = FontFamily.Monospace,
                                fontSize = 11.sp,
                            )
                        }
                        LazyColumn(Modifier.heightIn(max = 300.dp)) {
                            itemsIndexed(entries) { i, e ->
                                Row(
                                    modifier = Modifier.fillMaxWidth()
                                        .toggleable(i in ticked, enabled = !e.live && !busy, role = Role.Checkbox) { on ->
                                            tickedList = if (on) (ticked + i).toList() else (ticked - i).toList()
                                        }
                                        .padding(vertical = 8.dp),
                                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    Checkbox(
                                        checked = i in ticked,
                                        onCheckedChange = null,
                                        enabled = !e.live,
                                        colors = CheckboxDefaults.colors(checkedColor = UpscalerColors.Accent),
                                    )
                                    Text(
                                        e.title,
                                        color = if (e.live) UpscalerColors.Weak else UpscalerColors.Text,
                                        fontSize = 13.sp,
                                        maxLines = 2,
                                        overflow = TextOverflow.Ellipsis,
                                        modifier = Modifier.weight(1f),
                                    )
                                    Text(
                                        if (e.live) "LIVE" else e.seconds?.let { Formatters.duration(it.toLong()) }.orEmpty(),
                                        color = UpscalerColors.Weak,
                                        fontFamily = FontFamily.Monospace,
                                        fontSize = 10.sp,
                                    )
                                }
                            }
                        }
                    }
                }
                error?.let { Text(it, color = UpscalerColors.Bad, fontSize = 12.sp) }
                SegmentedModeBar(selected = mode, onSelect = { mode = it }, modifier = Modifier.fillMaxWidth())
                WishBar(app, mode)
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    CompactActionButton(label = "CANCEL", accent = false, enabled = !busy, onClick = onClose)
                    CompactActionButton(
                        label = if (ticked.isEmpty()) "SEND" else "SEND ${ticked.size}",
                        accent = true,
                        enabled = !busy && ticked.isNotEmpty(),
                    ) { send(ticked.sorted().mapNotNull { entries?.getOrNull(it)?.url }) }
                }
                if (AppPrefs.FOLLOW in features && !pictures) {
                    HorizontalDivider(color = UpscalerColors.Divider)
                    Text(
                        "Or follow it: your PC looks for new videos every 6 hours and handles them as chosen above.",
                        color = UpscalerColors.Weak,
                        fontSize = 12.sp,
                    )
                    CompactActionButton(label = if (busy) "ONE MOMENT…" else "FOLLOW", accent = false, enabled = !busy, onClick = { follow() })
                }
            }
        }
    }
}

/** The channels the PC follows, in the PC sheet. */
@Composable
fun FollowedChannels(app: UpscalerApp) {
    val cfg by app.vault.config.collectAsState()
    val scope = rememberCoroutineScope()
    var follows by remember { mutableStateOf<List<Follow>?>(null) }
    var note by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }

    fun run(work: suspend () -> String?) {
        busy = true
        note = null
        scope.launch {
            try {
                note = work()
                follows = app.api.follows(cfg)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                note = e.message ?: "Your PC didn't answer"
            }
            busy = false
        }
    }

    LaunchedEffect(cfg.lanHost, cfg.tailscaleHost, cfg.port, cfg.token, cfg.spkiSha256) {
        app.router.resolve(cfg)
        run { null }
    }

    Surface(modifier = Modifier.fillMaxWidth(), shape = UpscalerRadii.Sharp, color = UpscalerColors.Bg, border = BorderStroke(1.dp, UpscalerColors.Border)) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text("Followed channels", color = UpscalerColors.Text, fontWeight = FontWeight.Medium, fontSize = 13.sp)
            val list = follows
            if (list.isNullOrEmpty()) {
                Text(
                    "Send a channel or playlist link and tap FOLLOW: your PC then gets new videos by itself.",
                    color = UpscalerColors.Weak,
                    fontSize = 11.sp,
                    lineHeight = 15.sp,
                )
            }
            list?.forEach { f ->
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                        Text(f.title, color = UpscalerColors.Text, fontSize = 13.sp, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f))
                        CompactActionButton(label = "STOP", accent = false, enabled = !busy) {
                            run {
                                app.api.unfollow(cfg, f.id)
                                null
                            }
                        }
                    }
                    SegmentedModeBar(
                        selected = f.mode,
                        onSelect = { m ->
                            if (!busy && m != f.mode) run {
                                app.api.follow(cfg, f.url, m, f.wish)
                                null
                            }
                        },
                        modifier = Modifier.fillMaxWidth(),
                    )
                    if (f.mode == IngestMode.UPSCALE && f.wish.labels.isNotEmpty()) {
                        Text("Upscaled as ${f.wish.labels.joinToString(", ")}", color = UpscalerColors.Weak, fontSize = 11.sp)
                    }
                    f.error?.let { Text(it, color = UpscalerColors.Warn, fontSize = 11.sp) }
                }
            }
            note?.let { Text(it, color = UpscalerColors.Text, fontSize = 12.sp) }
            if (!list.isNullOrEmpty()) {
                CompactActionButton(label = if (busy) "ONE MOMENT…" else "LOOK NOW", accent = false, enabled = !busy) {
                    run {
                        when (val n = app.api.checkFollows(cfg)) {
                            0 -> "Nothing new"
                            1 -> "1 new video"
                            else -> "$n new videos"
                        }
                    }
                }
            }
        }
    }
}
