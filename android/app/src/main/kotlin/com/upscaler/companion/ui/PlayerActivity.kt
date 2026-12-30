package com.upscaler.companion.ui

import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.annotation.OptIn
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.Tracks
import androidx.media3.common.VideoSize
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.HttpDataSource
import androidx.media3.datasource.okhttp.OkHttpDataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.ui.compose.PlayerSurface
import androidx.media3.ui.compose.SURFACE_TYPE_SURFACE_VIEW
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.CopyPreset
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.LibraryItem
import com.upscaler.companion.data.clearPrivateSharedCache
import com.upscaler.companion.data.fetchFinished
import com.upscaler.companion.data.fetchSource
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import java.io.File

/** Plays a finished file straight from the PC, without saving it first. */
class PlayerActivity : ComponentActivity() {
    private var isPrivateItem: Boolean = false

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(
            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
        )
        super.onCreate(savedInstanceState)
        val key = intent.getStringExtra(KEY)
        if (key == null) {
            finish()
            return
        }
        isPrivateItem = intent.getBooleanExtra(PRIVATE, false)
        if (isPrivateItem) {
            window.setFlags(WindowManager.LayoutParams.FLAG_SECURE, WindowManager.LayoutParams.FLAG_SECURE)
        }
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        setContent {
            UpscalerTheme {
                Viewer(
                    app = application as UpscalerApp,
                    firstKey = key,
                    name = intent.getStringExtra(NAME).orEmpty(),
                    image = intent.getStringExtra(KIND) == "image",
                    includePrivate = isPrivateItem,
                    hasSourceHint = intent.getBooleanExtra(HAS_SOURCE, false),
                    initialCompare = intent.getBooleanExtra(START_COMPARE, false),
                    onClose = { finish() },
                )
            }
        }
    }

    override fun onStart() {
        super.onStart()
        val app = application as UpscalerApp
        app.onActivityStarted()
        if (isPrivateItem && !app.privateGalleryUnlocked.get()) {
            finish()
        }
    }

    override fun onStop() {
        super.onStop()
        val app = application as UpscalerApp
        val backgrounded = app.onActivityStopped(isChangingConfigurations)
        if (isPrivateItem && backgrounded && !isChangingConfigurations) {
            finish()
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        if (isPrivateItem && !isChangingConfigurations) {
            clearPrivateSharedCache(this)
        }
    }

    companion object {
        private const val KEY = "key"
        private const val NAME = "name"
        private const val KIND = "kind"
        private const val PRIVATE = "private"
        private const val HAS_SOURCE = "has_source"
        private const val START_COMPARE = "start_compare"

        fun intent(
            context: Context,
            key: String,
            name: String,
            kind: String?,
            includePrivate: Boolean = false,
            hasSource: Boolean = false,
            startCompare: Boolean = false,
        ): Intent = Intent(context, PlayerActivity::class.java)
            .putExtra(KEY, key)
            .putExtra(NAME, name)
            .putExtra(KIND, kind)
            .putExtra(PRIVATE, includePrivate)
            .putExtra(HAS_SOURCE, hasSource)
            .putExtra(START_COMPARE, startCompare)
    }
}

/** What stands in the way of playing. */
private enum class Trouble { NO_ANSWER, FORMAT, GONE, NO_ROOM, LOCKED }

@Composable
private fun Viewer(
    app: UpscalerApp,
    firstKey: String,
    name: String,
    image: Boolean,
    includePrivate: Boolean,
    hasSourceHint: Boolean,
    initialCompare: Boolean,
    onClose: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    val isCubiculum = firstKey.startsWith(LibraryItem.CUBICULUM_KEY_PREFIX) ||
        firstKey.startsWith(LibraryItem.FILM_DRAFT_KEY_PREFIX)
    // A copy may take the original's place.
    var key by rememberSaveable { mutableStateOf(firstKey) }
    var attempt by remember { mutableIntStateOf(0) }
    var ready by remember { mutableStateOf(false) }
    var trouble by remember { mutableStateOf<Trouble?>(null) }
    var busy by remember { mutableStateOf<String?>("Connecting to your PC…") }
    var note by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(attempt) {
        trouble = null
        busy = "Connecting to your PC…"
        ready = app.reachPc(wake = true) { busy = "Waking your PC…" }
        busy = null
        if (!ready) trouble = Trouble.NO_ANSWER
    }

    fun makeCopy() {
        scope.launch {
            note = null
            busy = "Making a copy this phone can play…"
            runCatching {
                val cfg = app.vault.current()
                var copy = app.api.makeCopy(cfg, firstKey, CopyPreset.PHONE)
                while (copy.state == "making") {
                    delay(1_000)
                    copy = app.api.library(cfg).firstOrNull { it.key == copy.key } ?: error("The copy was removed")
                    copy.fraction?.let { busy = "Making a copy this phone can play… ${(it * 100).toInt()}%" }
                }
                if (!copy.isReady) error(copy.error ?: "The copy didn't work")
                key = copy.key
                trouble = null
            }.onFailure { note = it.message }
            busy = null
        }
    }

    Box(Modifier.fillMaxSize().background(Color.Black), contentAlignment = Alignment.Center) {
        when {
            busy != null -> {
                Working(busy.orEmpty())
                PlayerCloseButton(
                    onClose = onClose,
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .statusBarsPadding()
                        .padding(horizontal = 12.dp, vertical = 10.dp),
                )
            }
            trouble != null -> {
                Column(
                    modifier = Modifier.padding(28.dp).navigationBarsPadding(),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(14.dp),
                ) {
                    Text(
                        when (trouble) {
                            Trouble.FORMAT -> if (isCubiculum) {
                                "This phone can't play this format directly."
                            } else {
                                "This phone can't play this format. Your PC can make a small copy that it can."
                            }
                            Trouble.GONE -> "This file isn't on your PC any more."
                            Trouble.LOCKED -> "Private gallery is locked — unlock it in Library first."
                            Trouble.NO_ROOM -> "This phone can't store the picture. Is there enough free space?"
                            else -> "Your PC doesn't answer. Is it on, with Officina running?"
                        },
                        color = UpscalerColors.Text, fontSize = 15.sp, textAlign = TextAlign.Center,
                    )
                    note?.let { Text(it, color = UpscalerColors.Bad, fontSize = 13.sp, textAlign = TextAlign.Center) }
                    if (trouble != Trouble.GONE && trouble != Trouble.LOCKED && !(trouble == Trouble.FORMAT && isCubiculum)) {
                        Button(
                            modifier = Modifier.height(42.dp),
                            shape = UpscalerRadii.Sharp,
                            colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent, contentColor = UpscalerColors.OnAccent),
                            onClick = { if (trouble == Trouble.FORMAT) makeCopy() else attempt++ },
                        ) {
                            Text(
                                text = if (trouble == Trouble.FORMAT) "MAKE A SMALL COPY" else "TRY AGAIN",
                                fontFamily = FontFamily.Monospace,
                                fontWeight = FontWeight.Bold,
                                fontSize = 12.sp,
                                letterSpacing = 0.5.sp,
                            )
                        }
                    }
                }
                PlayerCloseButton(
                    onClose = onClose,
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .statusBarsPadding()
                        .padding(horizontal = 12.dp, vertical = 10.dp),
                )
            }
            ready && image -> Picture(
                app = app,
                key = key,
                name = name,
                includePrivate = includePrivate,
                hasSourceHint = hasSourceHint,
                initialCompare = initialCompare,
                onClose = onClose,
            ) { trouble = if (it == Trouble.FORMAT && key != firstKey) Trouble.GONE else it }
            ready -> Video(app, key, name, includePrivate, onClose = onClose) { trouble = it }
        }
    }
}

/** Gets the picture onto this phone first: only a file can be read in parts. */
@Composable
private fun Picture(
    app: UpscalerApp,
    key: String,
    name: String,
    includePrivate: Boolean,
    hasSourceHint: Boolean,
    initialCompare: Boolean,
    onClose: () -> Unit,
    onTrouble: (Trouble) -> Unit,
) {
    val scope = rememberCoroutineScope()
    var file by remember(key) { mutableStateOf<File?>(null) }
    var percent by remember(key) { mutableStateOf<Int?>(null) }
    val canHaveSource = !key.startsWith(LibraryItem.FILM_DRAFT_KEY_PREFIX)
    var sourceAvailable by remember(key) { mutableStateOf(canHaveSource && hasSourceHint) }
    var compareActive by remember(key) { mutableStateOf(canHaveSource && initialCompare) }
    var sourceFile by remember(key) { mutableStateOf<File?>(null) }
    var loadingSource by remember(key) { mutableStateOf(false) }

    LaunchedEffect(key) {
        try {
            file = fetchFinished(
                app = app,
                key = key,
                name = name,
                includePrivate = includePrivate,
            ) { done, total -> if (total > 0) percent = (done * 100 / total).toInt() }
            if (canHaveSource && !sourceAvailable) {
                sourceAvailable = app.api.probeLibrarySource(
                    cfg = app.vault.current(),
                    key = key,
                    includePrivate = includePrivate,
                )
            }
            if (compareActive && sourceAvailable && sourceFile == null) {
                loadingSource = true
                sourceFile = runCatching {
                    fetchSource(app, key, name, includePrivate = includePrivate)
                }.getOrNull()
                if (sourceFile == null) compareActive = false
                loadingSource = false
            }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            app.diag.add("Getting a picture failed: ${e.javaClass.simpleName}")
            onTrouble(
                when {
                    ApiClient.isLost(e) -> Trouble.NO_ANSWER
                    e is ApiClient.PcException && (e.code == 401 || e.code == 403) -> Trouble.LOCKED
                    e is ApiClient.PcException -> Trouble.GONE
                    else -> Trouble.NO_ROOM
                }
            )
        }
    }
    when (val f = file) {
        null -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
            Working("Getting the picture…" + percent?.let { " $it%" }.orEmpty())
            PlayerCloseButton(
                onClose = onClose,
                modifier = Modifier
                    .align(Alignment.TopEnd)
                    .statusBarsPadding()
                    .padding(horizontal = 12.dp, vertical = 10.dp),
            )
        }
        else -> Box(Modifier.fillMaxSize()) {
            ZoomablePicture(
                file = f,
                name = name,
                onUnreadable = { onTrouble(Trouble.FORMAT) },
                modifier = Modifier.fillMaxSize(),
                compareFile = if (compareActive) sourceFile else null,
            )
            Row(
                modifier = Modifier
                    .align(Alignment.TopEnd)
                    .statusBarsPadding()
                    .padding(horizontal = 12.dp, vertical = 10.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                if (sourceAvailable) {
                    CompactActionButton(
                        label = when {
                            loadingSource -> "LOADING…"
                            compareActive -> "COMPARE · ON"
                            else -> "COMPARE"
                        },
                        accent = compareActive,
                        enabled = !loadingSource,
                        onClick = {
                            if (compareActive) {
                                compareActive = false
                            } else if (sourceFile != null) {
                                compareActive = true
                            } else {
                                loadingSource = true
                                scope.launch {
                                    val fetched = runCatching {
                                        fetchSource(app, key, name, includePrivate = includePrivate)
                                    }.getOrNull()
                                    sourceFile = fetched
                                    compareActive = fetched != null
                                    if (fetched == null) sourceAvailable = false
                                    loadingSource = false
                                }
                            }
                        },
                    )
                }
                PlayerCloseButton(onClose = onClose)
            }
        }
    }
}

@Composable
private fun PlayerCloseButton(onClose: () -> Unit, modifier: Modifier = Modifier) {
    Box(
        modifier = modifier
            .size(40.dp)
            .clip(UpscalerRadii.Sharp)
            .background(UpscalerColors.Bg.copy(alpha = 0.84f))
            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
            .clickable(onClick = onClose),
        contentAlignment = Alignment.Center,
    ) {
        Icon(Icons.Default.Close, contentDescription = "Close viewer", tint = UpscalerColors.Text, modifier = Modifier.size(18.dp))
    }
}

@Composable
private fun Working(text: String) {
    Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(14.dp)) {
        CircularProgressIndicator(color = UpscalerColors.Accent)
        Text(text, color = UpscalerColors.Text, fontSize = 14.sp)
    }
}

@OptIn(UnstableApi::class)
@Composable
private fun Video(
    app: UpscalerApp,
    key: String,
    name: String,
    includePrivate: Boolean,
    onClose: () -> Unit,
    onTrouble: (Trouble) -> Unit,
) {
    val context = LocalContext.current
    var position by rememberSaveable(key) { mutableLongStateOf(0L) }
    var durationMs by remember(key) { mutableLongStateOf(0L) }
    var isPlaying by remember(key) { mutableStateOf(true) }
    var isMuted by rememberSaveable(key) { mutableStateOf(false) }
    var controlsVisible by remember(key) { mutableStateOf(true) }
    var scrubbing by remember(key) { mutableStateOf(false) }
    var scrubFraction by remember(key) { mutableFloatStateOf(0f) }
    var videoAspect by remember(key) { mutableFloatStateOf(0f) }

    val player = remember(key) {
        val cfg = app.vault.current()
        val source = OkHttpDataSource.Factory(app.api.httpClientFor(cfg))
            .setDefaultRequestProperties(app.api.headers(cfg, includePrivate = includePrivate))
        ExoPlayer.Builder(context)
            .setMediaSourceFactory(DefaultMediaSourceFactory(context).setDataSourceFactory(source))
            .setHandleAudioBecomingNoisy(true)
            .build()
            .apply {
                setMediaItem(MediaItem.fromUri(app.api.libraryFileUrl(cfg, key)))
                seekTo(position)
                volume = if (isMuted) 0f else 1f
                playWhenReady = true
                prepare()
            }
    }

    DisposableEffect(player) {
        val listener = object : Player.Listener {
            override fun onIsPlayingChanged(playing: Boolean) {
                isPlaying = playing
            }

            override fun onPlaybackStateChanged(playbackState: Int) {
                val d = player.duration
                if (d != C.TIME_UNSET && d > 0L) durationMs = d
            }

            override fun onVideoSizeChanged(videoSize: VideoSize) {
                if (videoSize.width > 0 && videoSize.height > 0) {
                    videoAspect = (videoSize.width * videoSize.pixelWidthHeightRatio) / videoSize.height.toFloat()
                }
            }

            override fun onPlayerError(error: PlaybackException) {
                app.diag.add("Playing failed: ${error.errorCodeName}")
                position = player.currentPosition
                val httpCode = generateSequence(error.cause) { it.cause }
                    .filterIsInstance<HttpDataSource.InvalidResponseCodeException>()
                    .firstOrNull()
                    ?.responseCode
                onTrouble(
                    when {
                        httpCode == 401 || httpCode == 403 -> Trouble.LOCKED
                        error.errorCode == PlaybackException.ERROR_CODE_IO_BAD_HTTP_STATUS ||
                            error.errorCode == PlaybackException.ERROR_CODE_IO_FILE_NOT_FOUND -> Trouble.GONE
                        error.errorCode in 2000..2999 -> Trouble.NO_ANSWER
                        else -> Trouble.FORMAT
                    }
                )
            }

            override fun onTracksChanged(tracks: Tracks) {
                // Without a decoder for the picture it would only play the sound (ProRes/DNxHR guard).
                val video = tracks.groups.filter { it.type == C.TRACK_TYPE_VIDEO }
                if (video.isNotEmpty() && video.none { it.isSupported }) {
                    app.diag.add("No decoder for ${video.first().getTrackFormat(0).sampleMimeType}")
                    onTrouble(Trouble.FORMAT)
                }
            }
        }
        player.addListener(listener)
        onDispose {
            position = player.currentPosition
            player.removeListener(listener)
            player.release()
        }
    }

    androidx.lifecycle.compose.LifecycleStartEffect(player) {
        onStopOrDispose { player.pause() }
    }

    LaunchedEffect(player, scrubbing) {
        while (true) {
            if (!scrubbing) {
                position = player.currentPosition.coerceAtLeast(0L)
                val d = player.duration
                if (d != C.TIME_UNSET && d > 0L) durationMs = d
            }
            delay(250L)
        }
    }

    LaunchedEffect(controlsVisible, isPlaying, scrubbing) {
        if (controlsVisible && isPlaying && !scrubbing) {
            delay(3_500L)
            controlsVisible = false
        }
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black)
            .clickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
            ) { controlsVisible = !controlsVisible },
        contentAlignment = Alignment.Center,
    ) {
        BoxWithConstraints(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
            val surfaceModifier = if (videoAspect > 0f && maxWidth.value > 0f && maxHeight.value > 0f) {
                val containerAspect = maxWidth.value / maxHeight.value
                if (videoAspect > containerAspect) {
                    Modifier.width(maxWidth).height(maxWidth / videoAspect)
                } else {
                    Modifier.height(maxHeight).width(maxHeight * videoAspect)
                }
            } else {
                Modifier.fillMaxSize()
            }
            PlayerSurface(
                player = player,
                surfaceType = SURFACE_TYPE_SURFACE_VIEW,
                modifier = surfaceModifier,
            )
        }

        if (controlsVisible || !isPlaying) {
            VideoTransportOverlay(
                title = name,
                isPlaying = isPlaying,
                isMuted = isMuted,
                positionMs = if (scrubbing && durationMs > 0L) (scrubFraction * durationMs).toLong() else position,
                durationMs = durationMs,
                onTogglePlay = {
                    if (player.isPlaying) {
                        player.pause()
                    } else {
                        if (player.playbackState == Player.STATE_ENDED) player.seekTo(0L)
                        player.play()
                    }
                },
                onToggleMute = {
                    isMuted = !isMuted
                    player.volume = if (isMuted) 0f else 1f
                },
                onScrub = { frac ->
                    scrubbing = true
                    scrubFraction = frac
                },
                onScrubFinished = {
                    if (durationMs > 0L) {
                        val target = (scrubFraction * durationMs).toLong().coerceIn(0L, durationMs)
                        player.seekTo(target)
                        position = target
                    }
                    scrubbing = false
                },
                onClose = onClose,
            )
        }
    }
}

/** Crisp Cold Steel + Signal Red Compose transport overlay for [PlayerSurface]. */
@Composable
private fun VideoTransportOverlay(
    title: String,
    isPlaying: Boolean,
    isMuted: Boolean,
    positionMs: Long,
    durationMs: Long,
    onTogglePlay: () -> Unit,
    onToggleMute: () -> Unit,
    onScrub: (Float) -> Unit,
    onScrubFinished: () -> Unit,
    onClose: () -> Unit,
) {
    val barBg = UpscalerColors.Bg.copy(alpha = 0.84f)
    Box(Modifier.fillMaxSize()) {
        Column(
            modifier = Modifier
                .align(Alignment.TopCenter)
                .fillMaxWidth()
                .background(barBg)
                .statusBarsPadding(),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(
                    text = title.ifBlank { "PLAYBACK" },
                    color = UpscalerColors.Text,
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.SemiBold,
                    fontSize = 12.sp,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f),
                )
                CompactActionButton(label = if (isMuted) "MUTED" else "AUDIO", accent = isMuted, onClick = onToggleMute)
                IconButton(onClick = onClose, modifier = Modifier.size(44.dp)) {
                    Icon(Icons.Default.Close, contentDescription = "Close player", tint = UpscalerColors.Text)
                }
            }
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
        }

        Column(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth()
                .background(barBg)
                .navigationBarsPadding(),
        ) {
            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
            Column(
                modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 8.dp),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                val frac = if (durationMs > 0L) (positionMs.toFloat() / durationMs.toFloat()).coerceIn(0f, 1f) else 0f
                Slider(
                    value = frac,
                    onValueChange = onScrub,
                    onValueChangeFinished = onScrubFinished,
                    enabled = durationMs > 0L,
                    colors = SliderDefaults.colors(
                        thumbColor = UpscalerColors.Accent,
                        activeTrackColor = UpscalerColors.Accent,
                        inactiveTrackColor = UpscalerColors.Border,
                    ),
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                )
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Box(
                        modifier = Modifier
                            .height(40.dp)
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Accent)
                            .border(1.dp, UpscalerColors.Accent, UpscalerRadii.Sharp)
                            .clickable(onClick = onTogglePlay)
                            .padding(horizontal = 16.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = if (isPlaying) "PAUSE" else "PLAY",
                            color = UpscalerColors.OnAccent,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                            fontWeight = FontWeight.Bold,
                            letterSpacing = 0.6.sp,
                        )
                    }
                    Text(
                        text = "${Formatters.duration(positionMs / 1000L)} / ${Formatters.duration(durationMs / 1000L)}",
                        color = UpscalerColors.Text,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                    )
                }
            }
        }
    }
}
