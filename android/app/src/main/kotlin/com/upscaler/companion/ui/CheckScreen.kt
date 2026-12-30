package com.upscaler.companion.ui

import android.content.Intent
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.Check
import com.upscaler.companion.data.CheckStatus
import com.upscaler.companion.data.PhoneReport
import com.upscaler.companion.work.UnifiedPushClient

/** Runs the phone check, shows what it found, surfaces WoL/UnifiedPush status, and sends to PC. */
@Composable
fun CheckScreen(app: UpscalerApp, onBack: () -> Unit) {
    val context = LocalContext.current
    val state by app.phoneCheck.state.collectAsState()
    val wakeTarget by app.prefs.wakeTarget.collectAsState()
    val pushEnabled by app.prefs.pushEnabled.collectAsState()
    val pushDistributor by app.prefs.pushDistributor.collectAsState()
    val pushEndpoint by app.prefs.pushEndpoint.collectAsState()
    val distributors = remember(context) { UnifiedPushClient.findDistributors(context) }
    val shareLabel = stringResource(R.string.check_share)
    val busy = state.step != null

    fun share(report: PhoneReport) {
        val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, report.toText())
        context.startActivity(Intent.createChooser(send, shareLabel))
    }

    Scaffold(
        containerColor = UpscalerColors.Bg,
        topBar = { UpscalerTopBar(title = stringResource(R.string.check_title), onBack = onBack) },
    ) { pad ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(pad)
                .verticalScroll(rememberScrollState())
                .padding(16.dp)
                .navigationBarsPadding(),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(stringResource(R.string.check_intro), color = UpscalerColors.Weak, fontSize = 13.sp, lineHeight = 18.sp)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(
                    modifier = Modifier.weight(1f).height(44.dp),
                    enabled = !busy,
                    shape = UpscalerRadii.Sharp,
                    colors = ButtonDefaults.buttonColors(containerColor = UpscalerColors.Accent, contentColor = UpscalerColors.OnAccent),
                    onClick = app::startPhoneCheck,
                ) {
                    Text(
                        text = stringResource(if (state.report == null) R.string.check_run else R.string.check_again).uppercase(),
                        fontFamily = FontFamily.Monospace,
                        fontWeight = FontWeight.Bold,
                        fontSize = 12.sp,
                        letterSpacing = 0.5.sp,
                    )
                }
                state.report?.let { report ->
                    OutlinedButton(
                        modifier = Modifier.weight(1f).height(44.dp),
                        shape = UpscalerRadii.Sharp,
                        border = BorderStroke(1.dp, UpscalerColors.Border),
                        onClick = { share(report) },
                    ) {
                        Text(
                            text = stringResource(R.string.check_share).uppercase(),
                            color = UpscalerColors.Text,
                            fontFamily = FontFamily.Monospace,
                            fontWeight = FontWeight.Bold,
                            fontSize = 12.sp,
                            letterSpacing = 0.5.sp,
                        )
                    }
                }
            }

            // Contextual UnifiedPush toggle — shown ONLY when a distributor is installed on this phone.
            if (distributors.isNotEmpty()) {
                val chosenDist = pushDistributor?.takeIf { it in distributors } ?: distributors.first()
                UpscalerSwitchRow(
                    title = "Instant Push Wakeups",
                    text = if (pushEnabled && !pushEndpoint.isNullOrBlank()) {
                        "Active via $chosenDist (RFC 8291 encrypted). Officina wakes this phone as soon as jobs finish."
                    } else if (pushEnabled) {
                        "Registering with $chosenDist…"
                    } else {
                        "Use $chosenDist (zero Google Play Services) for instant completion alerts without background polling."
                    },
                    checked = pushEnabled,
                    onChange = { on ->
                        if (on) UnifiedPushClient.register(app, chosenDist) else UnifiedPushClient.unregister(app)
                    },
                )
            }

            // Surface Modern Standby (S0ix) / Wake-on-LAN status & hint from PC health.
            wakeTarget?.takeIf { !it.status.isNullOrBlank() || !it.hint.isNullOrBlank() }?.let { wake ->
                UpscalerCard {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        val statusLabel = wake.status?.takeIf { it.isNotBlank() } ?: "WOL"
                        val tagColor = if (statusLabel.contains("ready", ignoreCase = true) || statusLabel.contains("ok", ignoreCase = true)) {
                            UpscalerColors.Good
                        } else {
                            UpscalerColors.Warn
                        }
                        StatusTag(text = statusLabel, color = tagColor)
                        Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Text("Wake-on-LAN (UDP :9 & :7)", color = UpscalerColors.Text, fontWeight = FontWeight.Medium, fontSize = 13.sp)
                            wake.hint?.takeIf { it.isNotBlank() }?.let { hint ->
                                Text(hint, color = UpscalerColors.Weak, fontSize = 12.sp, lineHeight = 16.sp)
                            }
                        }
                    }
                }
            }

            state.step?.let {
                Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                    CircularProgressIndicator(modifier = Modifier.size(18.dp), strokeWidth = 2.dp, color = UpscalerColors.Accent)
                    Text(it, color = UpscalerColors.Text, fontSize = 13.sp)
                }
            }
            state.delivery?.let {
                Text(it, color = if (state.delivered) UpscalerColors.Good else UpscalerColors.Warn, fontSize = 13.sp, lineHeight = 18.sp)
            }
            state.report?.checks?.sortedBy { it.status }?.forEach { CheckRow(it) }
        }
    }
}

@Composable
private fun CheckRow(check: Check) {
    val colour = when (check.status) {
        CheckStatus.FAIL -> UpscalerColors.Bad
        CheckStatus.WARN -> UpscalerColors.Warn
        CheckStatus.OK -> UpscalerColors.Good
        CheckStatus.INFO -> UpscalerColors.Weak
    }
    UpscalerCard {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            StatusTag(text = check.status.name, color = colour)
            Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(check.title, color = UpscalerColors.Text, fontWeight = FontWeight.Medium, fontSize = 13.sp)
                if (check.detail.isNotBlank()) {
                    Text(check.detail, color = UpscalerColors.Weak, fontSize = 12.sp, lineHeight = 16.sp, fontFamily = FontFamily.SansSerif)
                }
            }
        }
    }
}
