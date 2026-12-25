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

/** Runs the phone check, shows what it found and sends it to the PC. */
@Composable
fun CheckScreen(app: UpscalerApp, onBack: () -> Unit) {
    val context = LocalContext.current
    val state by app.phoneCheck.state.collectAsState()
    val busy = state.step != null

    fun share(report: PhoneReport) {
        val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, report.toText())
        context.startActivity(Intent.createChooser(send, context.getString(R.string.check_share)))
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
                ) { Text(stringResource(if (state.report == null) R.string.check_run else R.string.check_again)) }
                state.report?.let { report ->
                    OutlinedButton(
                        modifier = Modifier.weight(1f).height(44.dp),
                        shape = UpscalerRadii.Sharp,
                        border = BorderStroke(1.dp, UpscalerColors.Border),
                        onClick = { share(report) },
                    ) { Text(stringResource(R.string.check_share), color = UpscalerColors.Text) }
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
