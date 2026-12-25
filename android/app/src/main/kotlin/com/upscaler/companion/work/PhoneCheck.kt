package com.upscaler.companion.work

import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.content.Intent
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import androidx.core.app.NotificationManagerCompat
import androidx.work.WorkInfo
import androidx.work.WorkManager
import com.upscaler.companion.BuildConfig
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.bubble.BubbleService
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.Check
import com.upscaler.companion.data.CheckStatus
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.PhoneReport
import com.upscaler.companion.ui.BubbleActivity
import com.upscaler.companion.ui.CheckActivity
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * Checks everything the floating bubble depends on, and rehearses it for real: goes to the home
 * screen, has the bubble tap itself, and sees whether its panel opens and can read the clipboard.
 * Then sends the outcome to the PC, for phones that can't be connected to it by cable.
 */
class PhoneCheck(private val app: UpscalerApp) {
    data class State(val step: String? = null, val report: PhoneReport? = null, val delivery: String? = null, val delivered: Boolean = false)

    val state = MutableStateFlow(State())

    suspend fun run() {
        if (state.value.step != null) return
        state.value = State(step = "Checking settings")
        val checks = mutableListOf<Check>()
        suspend fun section(title: String, block: suspend () -> List<Check>) {
            checks += try {
                block()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                listOf(Check(title, CheckStatus.WARN, "Could not check: ${e.javaClass.simpleName} ${e.message.orEmpty()}"))
            }
        }
        section("Network", ::network)
        section("PC") { withContext(Dispatchers.IO) { pc() } }
        section("Permissions", ::permissions)
        section("Battery", ::battery)
        section("Bubble") { rehearse() }
        section("Waiting items", ::queue)
        section("Earlier stops", ::exits)
        val report = PhoneReport(
            device = "${Build.MANUFACTURER} ${Build.MODEL}",
            android = "Android ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT}, ${Build.DISPLAY})",
            appVersion = "${BuildConfig.VERSION_NAME} (${BuildConfig.VERSION_CODE}, ${BuildConfig.BUILD_TYPE})",
            madeAt = SimpleDateFormat("yyyy-MM-dd HH:mm", Locale.US).format(Date()),
            checks = checks,
            log = app.diag.lines(),
        )
        state.value = State(step = "Sending to the PC", report = report)
        deliver(report)
    }

    /** Sends the report now, or as soon as the PC can be reached. */
    private suspend fun deliver(report: PhoneReport) {
        val cfg = app.vault.current()
        val (text, delivered) = try {
            check(cfg.isPaired) { "This phone isn't paired" }
            app.api.sendReport(cfg, report.toJson())
            ReportWorker.forget(app)
            "Sent. It now shows in Upscaler on ${cfg.pcName}." to true
        } catch (e: CancellationException) {
            throw e
        } catch (e: ApiClient.PcTooOldException) {
            "Upscaler on the PC is too old to receive this. Update it and run the check again, or use Share." to false
        } catch (e: Exception) {
            if (cfg.isPaired) {
                ReportWorker.sendLater(app, report)
                "Could not reach the PC (${e.message ?: e.javaClass.simpleName}). It will be sent when Upscaler is open there, or use Share." to false
            } else {
                "This phone isn't paired with a PC, so nothing was sent. Pair it, or use Share." to false
            }
        }
        state.value = State(report = report, delivery = text, delivered = delivered)
    }

    // ---- The checks

    private fun network(): List<Check> {
        val cm = app.getSystemService(ConnectivityManager::class.java)
        val caps = cm.getNetworkCapabilities(cm.activeNetwork)
            ?: return listOf(Check("Wi-Fi", CheckStatus.FAIL, "No network. Links wait until Wi-Fi is back."))
        val wifi = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
        val metered = !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
        return buildList {
            add(
                when {
                    !wifi -> Check("Wi-Fi", CheckStatus.WARN, "Not on Wi-Fi. Links wait until it is.")
                    metered -> Check("Wi-Fi", CheckStatus.FAIL, "This Wi-Fi is marked as metered, so links are never sent. In its Wi-Fi settings, set usage to unmetered.")
                    else -> Check("Wi-Fi", CheckStatus.OK, "Connected, unmetered")
                }
            )
            if (caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) {
                add(Check("VPN", CheckStatus.WARN, "A VPN is on and may block the PC on your home network."))
            }
            if (cm.restrictBackgroundStatus == ConnectivityManager.RESTRICT_BACKGROUND_STATUS_ENABLED) {
                add(Check("Data Saver", CheckStatus.WARN, "On. It can hold back sending on metered networks."))
            }
        }
    }

    private suspend fun pc(): List<Check> {
        var cfg = app.vault.current()
        if (!cfg.isPaired) return listOf(Check("Pairing", CheckStatus.FAIL, "Not paired. Scan the code in Upscaler on the PC."))
        if (!LanGuard.isPrivateLanHost(cfg.host)) return listOf(Check("Pairing", CheckStatus.FAIL, "The PC's address isn't on a home network."))
        if (!app.api.ping(cfg) && app.finder.find()) cfg = app.vault.current()
        val start = System.nanoTime()
        if (!app.api.ping(cfg)) {
            return listOf(Check("PC", CheckStatus.FAIL, "No answer from ${cfg.host}:${cfg.port}. Is Upscaler open there, with its LAN switch on, and allowed through the Windows firewall?"))
        }
        val ms = (System.nanoTime() - start) / 1_000_000
        return listOf(
            Check("PC", CheckStatus.OK, "${cfg.pcName} answered in $ms ms"),
            runCatching { app.api.health(cfg) }.fold(
                { Check("Pairing", CheckStatus.OK, "The PC accepts this phone") },
                { Check("Pairing", CheckStatus.FAIL, "The PC refused: ${it.message}. Pair again.") },
            ),
        )
    }

    private fun permissions(): List<Check> = listOf(
        if (Settings.canDrawOverlays(app)) {
            Check("Display over other apps", CheckStatus.OK, "Allowed")
        } else {
            Check("Display over other apps", CheckStatus.FAIL, "Not allowed. Turn the bubble on in the app to be taken there.")
        },
        if (NotificationManagerCompat.from(app).areNotificationsEnabled()) {
            Check("Notifications", CheckStatus.OK, "Allowed")
        } else {
            Check("Notifications", CheckStatus.INFO, "Off. The bubble works, but without its Hide button.")
        },
    )

    private fun battery(): List<Check> {
        val power = app.getSystemService(PowerManager::class.java)
        val restricted = Build.VERSION.SDK_INT >= Build.VERSION_CODES.P &&
            app.getSystemService(ActivityManager::class.java).isBackgroundRestricted
        val unrestricted = power.isIgnoringBatteryOptimizations(app.packageName)
        val strict = STRICT_BRANDS.any { Build.MANUFACTURER.contains(it, ignoreCase = true) }
        return buildList {
            add(
                when {
                    restricted -> Check("Battery", CheckStatus.FAIL, "Restricted: Android may stop the bubble. In App info, Battery, choose Unrestricted.")
                    unrestricted -> Check("Battery", CheckStatus.OK, "Unrestricted")
                    strict -> Check("Battery", CheckStatus.WARN, "Optimised. ${Build.MANUFACTURER} phones often stop such apps. If the bubble disappears, choose Unrestricted in App info, Battery.")
                    else -> Check("Battery", CheckStatus.OK, "Optimised, which is normally fine")
                }
            )
            if (power.isPowerSaveMode) add(Check("Battery Saver", CheckStatus.WARN, "On. It can delay sending."))
        }
    }

    private suspend fun rehearse(): List<Check> {
        if (!Settings.canDrawOverlays(app)) return listOf(Check("Bubble", CheckStatus.FAIL, "Not tested: it may not show over other apps."))
        val wasOn = app.bubble.enabled.value
        app.diag.add("Rehearsal started, bubble was ${if (wasOn) "on" else "off"}")
        if (!wasOn) app.bubble.setEnabled(true)
        val opened = CompletableDeferred<Unit>()
        val focused = CompletableDeferred<BubbleActivity.Clip>()
        return try {
            withContext(Dispatchers.Main) {
                BubbleService.startIfEnabled(app)
                delay(1000)
                // Longer than the 10 s in which Android still lets an app that just left the screen open things.
                state.value = State(step = "Testing the bubble. Leave the phone alone for 15 seconds.")
                app.startActivity(Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_HOME).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                delay(11_000)
                val away = !CheckActivity.visible.value
                val probe = CompletableDeferred<BubbleService.Probe>()
                BubbleActivity.rehearsal = BubbleActivity.Rehearsal(opened, focused)
                BubbleService.probes.emit(probe)
                val seen = withTimeoutOrNull(3000) { probe.await() }
                val clip = if (seen == null) null else withTimeoutOrNull(5000) { focused.await() }
                BubbleActivity.rehearsal = null
                app.startActivity(
                    Intent(app, CheckActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
                )
                val back = withTimeoutOrNull(3000) { CheckActivity.visible.first { it } } != null
                buildList {
                    if (!away) add(Check("Home screen", CheckStatus.WARN, "The app stayed in front, so the test below was easier than real use."))
                    add(
                        when {
                            seen == null -> Check("Bubble", CheckStatus.FAIL, "It isn't running. The phone stopped it or never let it start.")
                            !seen.visible || !seen.drawn -> Check("Bubble", CheckStatus.FAIL, "Running but not on screen: ${seen.detail}")
                            else -> Check("Bubble", CheckStatus.OK, "On screen over the home screen: ${seen.detail}")
                        }
                    )
                    if (seen != null) {
                        add(
                            when {
                                clip != null -> Check("Bubble panel", CheckStatus.OK, "Opened from the home screen")
                                opened.isCompleted -> Check("Bubble panel", CheckStatus.FAIL, "Opened but never got focus, so it can't read a copied link.")
                                else -> Check(
                                    "Bubble panel", CheckStatus.FAIL,
                                    "The phone blocked it from opening${seen.tapError?.let { " ($it)" }.orEmpty()}. Look in App info for a permission such as \"Open new windows while running in the background\".",
                                )
                            }
                        )
                    }
                    when (clip) {
                        null -> {}
                        BubbleActivity.Clip.LINK -> add(Check("Clipboard", CheckStatus.OK, "Readable, and holds a link"))
                        BubbleActivity.Clip.NO_LINK -> add(Check("Clipboard", CheckStatus.OK, "Readable, though it holds no link now"))
                        BubbleActivity.Clip.EMPTY -> add(Check("Clipboard", CheckStatus.WARN, "Empty, or the phone hides it. Copy a link in another app and run the check again."))
                    }
                    if (!back) add(Check("Returning to the app", CheckStatus.WARN, "The phone didn't let the app come back by itself."))
                }
            }
        } finally {
            BubbleActivity.rehearsal = null
            if (!wasOn) {
                app.bubble.setEnabled(false)
                BubbleService.stop(app)
            }
        }
    }

    private suspend fun queue(): List<Check> {
        val items = app.db.dao().getAll()
        val errors = items.mapNotNull { it.lastError }.distinct().take(3)
        val jobs = IngestWorker.Kind.entries.map { kind ->
            val infos = WorkManager.getInstance(app).getWorkInfosForUniqueWorkFlow(kind.workName).first()
            val now = infos.filter { !it.state.isFinished }.ifEmpty { infos.takeLast(1) }
            "${kind.name.lowercase()} job: " + now.joinToString { i ->
                val why = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && i.stopReason != WorkInfo.STOP_REASON_NOT_STOPPED) ", last stop reason ${i.stopReason}" else ""
                "${i.state.name.lowercase()}, tried ${i.runAttemptCount} times$why"
            }.ifEmpty { "never used" }
        }.joinToString("; ")
        return listOf(
            if (items.isEmpty()) {
                Check("Waiting items", CheckStatus.OK, "None. $jobs")
            } else {
                val what = "${items.count { it.isLink }} link(s) and ${items.count { it.isMedia }} file(s) and ${items.count { it.isMake }} picture(s) to make waiting, ${items.count { it.refused }} of them refused by the PC"
                Check("Waiting items", CheckStatus.WARN, (listOf(what) + errors + jobs).joinToString(". "))
            }
        )
    }

    private fun exits(): List<Check> = buildList {
        app.diag.lastCrash()?.let { add(Check("Last crash", CheckStatus.WARN, it)) }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val fmt = SimpleDateFormat("MM-dd HH:mm", Locale.US)
            val past = app.getSystemService(ActivityManager::class.java).getHistoricalProcessExitReasons(null, 0, 8)
            val bad = past.any { it.reason in BAD_EXITS }
            val list = past.joinToString("\n") { "${fmt.format(Date(it.timestamp))} ${exitName(it.reason)}${it.description?.let { d -> " ($d)" }.orEmpty()}" }
            add(Check("Earlier stops", if (bad) CheckStatus.WARN else CheckStatus.INFO, list.ifEmpty { "None recorded" }))
        }
    }

    private fun exitName(reason: Int) = when (reason) {
        ApplicationExitInfo.REASON_ANR -> "app froze"
        ApplicationExitInfo.REASON_CRASH, ApplicationExitInfo.REASON_CRASH_NATIVE -> "crash"
        ApplicationExitInfo.REASON_LOW_MEMORY -> "low memory"
        ApplicationExitInfo.REASON_EXCESSIVE_RESOURCE_USAGE -> "used too much power or memory"
        ApplicationExitInfo.REASON_SIGNALED -> "killed by the system"
        ApplicationExitInfo.REASON_USER_REQUESTED -> "stopped by the user or an update"
        ApplicationExitInfo.REASON_USER_STOPPED -> "user switched"
        ApplicationExitInfo.REASON_PERMISSION_CHANGE -> "permission changed"
        ApplicationExitInfo.REASON_EXIT_SELF -> "closed itself"
        ApplicationExitInfo.REASON_OTHER -> "other, by the system"
        else -> "reason $reason"
    }

    companion object {
        private val STRICT_BRANDS = listOf("xiaomi", "redmi", "poco", "huawei", "honor", "oppo", "vivo", "oneplus", "realme", "samsung", "meizu", "tecno", "infinix")
        private val BAD_EXITS = setOf(
            ApplicationExitInfo.REASON_ANR,
            ApplicationExitInfo.REASON_CRASH,
            ApplicationExitInfo.REASON_CRASH_NATIVE,
            ApplicationExitInfo.REASON_EXCESSIVE_RESOURCE_USAGE,
        )
    }
}
