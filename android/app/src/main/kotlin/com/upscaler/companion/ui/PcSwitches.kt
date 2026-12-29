package com.upscaler.companion.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.AppPrefs
import kotlinx.coroutines.launch

/** Switches for what the PC's version can do; nothing for an older one. */
@Composable
fun PcSwitches(app: UpscalerApp) {
    val features by app.prefs.features.collectAsState()
    val autoSave by app.prefs.autoSave.collectAsState()
    val withGallery = rememberGalleryAccess()
    if (AppPrefs.LIBRARY !in features) return
    UpscalerSwitchRow(
        title = "Save finished files to this phone",
        text = "They go to your gallery by themselves over Wi-Fi. Large videos can take a lot of space.",
        checked = autoSave,
        onChange = { on -> if (on) withGallery({ app.prefs.setAutoSave(true) }, {}) else app.prefs.setAutoSave(false) },
    )
    WakeSwitch(app)
    if (AppPrefs.FOLLOW in features) FollowedChannels(app)
}

@Composable
private fun WakeSwitch(app: UpscalerApp) {
    val on by app.prefs.wakePc.collectAsState()
    val target by app.prefs.wakeTarget.collectAsState()
    val scope = rememberCoroutineScope()
    var testing by remember { mutableStateOf(false) }
    var result by remember { mutableStateOf<String?>(null) }

    fun test() {
        val wake = target ?: return
        scope.launch {
            testing = true
            result = null
            val cfg = app.vault.current()
            result = if (app.api.ping(cfg)) {
                "Your PC is awake now. Put it to sleep, then test again."
            } else {
                val start = System.nanoTime()
                if (app.waker.wake(cfg, wake)) {
                    "It works: your PC answered after ${(System.nanoTime() - start) / 1_000_000_000} seconds."
                } else {
                    "No answer in 45 seconds. Your PC must be asleep, not shut down, and its network card must be allowed to wake it."
                }
            }
            testing = false
        }
    }

    UpscalerSwitchRow(
        title = "Wake the PC",
        text = if (target == null) {
            "Your PC hasn't said how to wake it yet. Open this app once while it is on."
        } else {
            "When you send something, sync or open the library and your PC is asleep, wake it first (UDP :9 & :7)."
        },
        checked = on && target != null,
        enabled = target != null,
        onChange = app.prefs::setWakePc,
    ) {
        target?.let { wake ->
            if (!wake.status.isNullOrBlank() || !wake.hint.isNullOrBlank()) {
                Row(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    wake.status?.takeIf { it.isNotBlank() }?.let { status ->
                        val color = if (status.contains("ready", ignoreCase = true) || status.contains("ok", ignoreCase = true)) {
                            UpscalerColors.Good
                        } else {
                            UpscalerColors.Warn
                        }
                        StatusTag(text = status, color = color)
                    }
                    wake.hint?.takeIf { it.isNotBlank() }?.let { hint ->
                        Text(hint, color = UpscalerColors.Weak, fontSize = 11.sp, lineHeight = 15.sp)
                    }
                }
            }
        }
        if (on && target != null) {
            result?.let { Text(it, color = UpscalerColors.Text, fontSize = 12.sp) }
            CompactActionButton(label = if (testing) "WAKING YOUR PC…" else "TEST", accent = false, enabled = !testing, onClick = ::test)
        }
    }
}
