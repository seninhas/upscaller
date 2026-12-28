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
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.Tracks
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.HttpDataSource
import androidx.media3.datasource.okhttp.OkHttpDataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.ui.PlayerView
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.CopyPreset
import com.upscaler.companion.data.LibraryItem
import com.upscaler.companion.data.clearPrivateSharedCache
import com.upscaler.companion.data.fetchFinished
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import java.io.File

/** Plays a finished file straight from the PC, without saving it first. */
class PlayerActivity : ComponentActivity() {
    private var isPrivateItem: Boolean = false

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(SystemBarStyle.dark(0), SystemBarStyle.dark(0))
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

        fun intent(
            context: Context,
            key: String,
            name: String,
            kind: String?,
            includePrivate: Boolean = false,
        ): Intent = Intent(context, PlayerActivity::class.java)
            .putExtra(KEY, key)
            .putExtra(NAME, name)
            .putExtra(KIND, kind)
            .putExtra(PRIVATE, includePrivate)
    }
}

/** What stands in the way of playing. */
private enum class Trouble { NO_ANSWER, FORMAT, GONE, NO_ROOM, LOCKED }

@Composable
private fun Viewer(app: UpscalerApp, firstKey: String, name: String, image: Boolean, includePrivate: Boolean) {
    val scope = rememberCoroutineScope()
    val isCubiculum = firstKey.startsWith(LibraryItem.CUBICULUM_KEY_PREFIX)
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
            busy != null -> Working(busy.orEmpty())
            trouble != null -> Column(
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
                        shape = UpscalerRadii.Sharp,
                        colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent, contentColor = UpscalerColors.OnAccent),
                        onClick = { if (trouble == Trouble.FORMAT) makeCopy() else attempt++ },
                    ) { Text(if (trouble == Trouble.FORMAT) "Make a small copy" else "Try again") }
                }
            }
            ready && image -> Picture(app, key, name, includePrivate) { trouble = if (it == Trouble.FORMAT && key != firstKey) Trouble.GONE else it }
            ready -> Video(app, key, includePrivate) { trouble = it }
        }
    }
}

/** Gets the picture onto this phone first: only a file can be read in parts. */
@Composable
private fun Picture(app: UpscalerApp, key: String, name: String, includePrivate: Boolean, onTrouble: (Trouble) -> Unit) {
    var file by remember(key) { mutableStateOf<File?>(null) }
    var percent by remember(key) { mutableStateOf<Int?>(null) }
    LaunchedEffect(key) {
        try {
            file = fetchFinished(
                app = app,
                key = key,
                name = name,
                includePrivate = includePrivate,
            ) { done, total -> if (total > 0) percent = (done * 100 / total).toInt() }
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
        null -> Working("Getting the picture…" + percent?.let { " $it%" }.orEmpty())
        else -> ZoomablePicture(f, name, onUnreadable = { onTrouble(Trouble.FORMAT) }, modifier = Modifier.fillMaxSize())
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
private fun Video(app: UpscalerApp, key: String, includePrivate: Boolean, onTrouble: (Trouble) -> Unit) {
    val context = LocalContext.current
    var position by rememberSaveable(key) { mutableStateOf(0L) }
    val player = remember(key) {
        val cfg = app.vault.current()
        val source = OkHttpDataSource.Factory(app.api.httpClient)
            .setDefaultRequestProperties(app.api.headers(cfg, includePrivate = includePrivate))
        ExoPlayer.Builder(context)
            .setMediaSourceFactory(DefaultMediaSourceFactory(context).setDataSourceFactory(source))
            .setHandleAudioBecomingNoisy(true)
            .build()
            .apply {
                setMediaItem(MediaItem.fromUri(app.api.libraryFileUrl(cfg, key)))
                seekTo(position)
                playWhenReady = true
                prepare()
            }
    }
    DisposableEffect(player) {
        val listener = object : Player.Listener {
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
                // Without a decoder for the picture it would only play the sound.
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
    AndroidView(
        factory = { PlayerView(it).apply { setShowNextButton(false); setShowPreviousButton(false) } },
        update = { it.player = player },
        modifier = Modifier.fillMaxSize().navigationBarsPadding(),
    )
}
