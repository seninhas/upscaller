package com.upscaler.companion.ui

import android.appwidget.AppWidgetManager
import android.content.ComponentName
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
import com.upscaler.companion.work.PostWorker
import com.upscaler.companion.work.Widget
import com.upscaler.companion.work.WidgetWorker
import kotlinx.coroutines.launch

/** Switches for what the PC's version can do; nothing for an older one. */
@Composable
fun PcSwitches(app: UpscalerApp) {
    val config by app.vault.config.collectAsState()
    val features by app.prefs.features.collectAsState()
    val autoSave by app.prefs.autoSave.collectAsState()
    val cellularTailscale by app.prefs.cellularTailscale.collectAsState()
    val withGallery = rememberGalleryAccess()

    if (config.isPaired) {
        val hasTailscale = !config.tailscaleHost.isNullOrBlank() || AppPrefs.TAILSCALE in features
        UpscalerSwitchRow(
            title = "Cellular Tailscale Sync",
            text = if (hasTailscale) {
                "Allow uploads and background sync over mobile data when connected to your PC via Tailscale."
            } else {
                "Allow uploads over mobile data when Tailscale is configured on Officina."
            },
            checked = cellularTailscale,
            onChange = app.prefs::setCellularTailscale,
        )
    }

    if (AppPrefs.LIBRARY !in features) return
    UpscalerSwitchRow(
        title = "Save finished files to this phone",
        text = "They go to your gallery by themselves over Wi-Fi. Large videos can take a lot of space.",
        checked = autoSave,
        onChange = { on -> if (on) withGallery({ app.prefs.setAutoSave(true) }, {}) else app.prefs.setAutoSave(false) },
    )
    if (AppPrefs.OUTBOX in features) ReceiveSwitch(app)
    if (AppPrefs.BACKUP in features) BackupSwitch(app)
    WidgetSwitch(app)
    WakeSwitch(app)
    if (AppPrefs.FOLLOW in features) FollowedChannels(app)
}

@Composable
private fun ReceiveSwitch(app: UpscalerApp) {
    val on by app.prefs.receive.collectAsState()
    UpscalerSwitchRow(
        title = "Receive from the PC",
        text = "Files, links and texts that you send to this phone in Officina. Pictures and videos go to your gallery, other files to Downloads. Nothing opens by itself.",
        checked = on,
        onChange = {
            app.prefs.setReceive(it)
            PostWorker.schedule(app)
            app.receiveNow()
        },
    )
}

@Composable
private fun WidgetSwitch(app: UpscalerApp) {
    val hides by app.prefs.widgetHides.collectAsState()
    val manager = remember { AppWidgetManager.getInstance(app) }
    UpscalerSwitchRow(
        title = "Hide names on the widget",
        text = "The home screen widget then shows progress, but no names or pictures. Private works never show there.",
        checked = hides,
        onChange = {
            app.prefs.setWidgetHides(it)
            Widget.draw(app)
            WidgetWorker.enqueue(app)
        },
    ) {
        if (manager?.isRequestPinAppWidgetSupported == true && !Widget.isPlaced(app)) {
            CompactActionButton(label = "ADD WIDGET", accent = false, onClick = {
                manager.requestPinAppWidget(ComponentName(app, Widget::class.java), null, null)
            })
        }
    }
}

@Composable
private fun WakeSwitch(app: UpscalerApp) {
    val on by app.prefs.wakePc.collectAsState()
    val target by app.prefs.wakeTarget.collectAsState()
    val canWake = target?.canWake == true
    val scope = rememberCoroutineScope()
    var testing by remember { mutableStateOf(false) }
    var result by remember { mutableStateOf<String?>(null) }

    fun test() {
        val wake = target?.takeIf { it.canWake } ?: return
        scope.launch {
            testing = true
            result = null
            val cfg = app.vault.current()
            result = if (app.router.resolve(cfg) != null || app.api.ping(cfg)) {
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
        text = if (!canWake) {
            "Your PC hasn't reported a Wake-on-LAN MAC address yet. Open this app once while it is on."
        } else {
            "When you send something, sync or open the library and your PC is asleep, wake it first (UDP :9 & :7)."
        },
        checked = on && canWake,
        enabled = canWake,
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
        if (on && canWake) {
            result?.let { Text(it, color = UpscalerColors.Text, fontSize = 12.sp) }
            CompactActionButton(label = if (testing) "WAKING YOUR PC…" else "TEST", accent = false, enabled = !testing, onClick = { test() })
        }
    }
}
