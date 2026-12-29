package com.upscaler.companion.work

import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.os.PowerManager
import androidx.core.app.NotificationManagerCompat
import androidx.work.WorkInfo
import androidx.work.WorkManager
import com.upscaler.companion.BuildConfig
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ApiClient
import com.upscaler.companion.data.Check
import com.upscaler.companion.data.CheckStatus
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.PhoneReport
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withContext
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * Checks network, PC pairing, permissions, battery, queue health, and recent process exits,
 * then sends the outcome to the PC for phones that can't be connected by cable.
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
            "Sent. It now shows in Officina on ${cfg.pcName}." to true
        } catch (e: CancellationException) {
            throw e
        } catch (e: ApiClient.PcTooOldException) {
            "Officina on the PC is too old to receive this. Update it and run the check again, or use Share." to false
        } catch (e: Exception) {
            if (cfg.isPaired) {
                ReportWorker.sendLater(app, report)
                "Could not reach the PC (${e.message ?: e.javaClass.simpleName}). It will be sent when Officina is open there, or use Share." to false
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
        val physicalUnmetered = app.unmeteredTracker.hasPhysicalUnmeteredWifi.value
        val vpn = caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
        val wifi = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) || physicalUnmetered
        val metered = !physicalUnmetered && !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
        return buildList {
            add(
                when {
                    physicalUnmetered && vpn -> Check("Wi-Fi", CheckStatus.OK, "Unmetered physical Wi-Fi active under VPN")
                    !wifi -> Check("Wi-Fi", CheckStatus.WARN, "Not on Wi-Fi. Links wait until it is.")
                    metered -> Check("Wi-Fi", CheckStatus.FAIL, "This Wi-Fi is marked as metered, so links are never sent. In its Wi-Fi settings, set usage to unmetered.")
                    else -> Check("Wi-Fi", CheckStatus.OK, "Connected, unmetered")
                }
            )
            if (vpn) {
                add(
                    Check(
                        "VPN",
                        if (physicalUnmetered) CheckStatus.INFO else CheckStatus.WARN,
                        if (physicalUnmetered) "Active (e.g. Tailscale). VPN-aware Wi-Fi metering is enabled."
                        else "A VPN is on and may block the PC on your home network.",
                    )
                )
            }
            if (cm.restrictBackgroundStatus == ConnectivityManager.RESTRICT_BACKGROUND_STATUS_ENABLED) {
                add(Check("Data Saver", CheckStatus.WARN, "On. It can hold back sending on metered networks."))
            }
        }
    }

    private suspend fun pc(): List<Check> {
        var cfg = app.vault.current()
        if (!cfg.isPaired) return listOf(Check("Pairing", CheckStatus.FAIL, "Not paired. Scan the code in Officina on the PC."))
        if (!LanGuard.isPrivateLanHost(cfg.activeHost())) return listOf(Check("Pairing", CheckStatus.FAIL, "The PC's address isn't on a home network."))
        val resolved = app.router.resolve(cfg, forceRefresh = true)
        if (resolved == null && !app.api.ping(cfg) && app.finder.find()) cfg = app.vault.current()
        val start = System.nanoTime()
        if (!app.api.ping(cfg)) {
            return listOf(Check("PC", CheckStatus.FAIL, "No answer from ${cfg.activeHost()}:${cfg.port}. Is Officina open there, with its LAN switch on, and allowed through the Windows firewall?"))
        }
        val ms = (System.nanoTime() - start) / 1_000_000
        val transport = if (cfg.usesTls) "SPKI-pinned TLS 1.3" else "LAN HTTP (v1)"
        return buildList {
            add(Check("PC", CheckStatus.OK, "${cfg.pcName} answered in $ms ms via ${app.router.currentHost(cfg)} ($transport)"))
            val health = runCatching { app.health(cfg) }
            add(
                health.fold(
                    { Check("Pairing", CheckStatus.OK, "The PC accepts this phone") },
                    { Check("Pairing", CheckStatus.FAIL, "The PC refused: ${it.message}. Pair again.") },
                )
            )
            health.getOrNull()?.wake?.let { wake ->
                if (!wake.status.isNullOrBlank() || !wake.hint.isNullOrBlank()) {
                    val detail = listOfNotNull(wake.status, wake.hint).joinToString(" · ")
                    add(Check("Wake-on-LAN", CheckStatus.INFO, detail))
                }
            }
        }
    }

    private fun permissions(): List<Check> = listOf(
        if (NotificationManagerCompat.from(app).areNotificationsEnabled()) {
            Check("Notifications", CheckStatus.OK, "Allowed")
        } else {
            Check("Notifications", CheckStatus.INFO, "Off. Uploads still work, but completion notifications will not appear.")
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
                    restricted -> Check("Battery", CheckStatus.FAIL, "Restricted: Android may stop background sync. In App info, Battery, choose Unrestricted.")
                    unrestricted -> Check("Battery", CheckStatus.OK, "Unrestricted")
                    strict -> Check("Battery", CheckStatus.WARN, "Optimised. ${Build.MANUFACTURER} phones often pause background jobs. If uploads stall, choose Unrestricted in App info, Battery.")
                    else -> Check("Battery", CheckStatus.OK, "Optimised, which is normally fine")
                }
            )
            if (power.isPowerSaveMode) add(Check("Battery Saver", CheckStatus.WARN, "On. It can delay sending."))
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
