package com.upscaler.companion.ui

import android.Manifest
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.bubble.BubbleService

/** Turns the floating bubble on and off, asking for the permission it needs the first time. */
@Composable
fun BubbleSwitch(app: UpscalerApp) {
    val context = LocalContext.current
    val enabled by app.bubble.enabled.collectAsState()
    var explain by remember { mutableStateOf(false) }

    // Refusing notifications is fine: the bubble works, only without its "Hide bubble" button.
    val askNotifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {}

    fun turnOn() {
        app.bubble.setEnabled(true)
        BubbleService.startIfEnabled(context)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            askNotifications.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    val openSettings = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) {
        if (Settings.canDrawOverlays(context)) {
            turnOn()
        } else {
            Toast.makeText(context, R.string.bubble_permission_missing, Toast.LENGTH_LONG).show()
        }
    }

    fun set(on: Boolean) {
        when {
            !on -> {
                app.bubble.setEnabled(false)
                BubbleService.stop(context)
            }
            Settings.canDrawOverlays(context) -> turnOn()
            else -> explain = true
        }
    }

    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = UpscalerRadii.Sharp,
        color = UpscalerColors.Bg,
        border = BorderStroke(1.dp, UpscalerColors.Border),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .toggleable(value = enabled, role = Role.Switch, onValueChange = ::set)
                .padding(horizontal = 12.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(modifier = Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(stringResource(R.string.bubble_setting), color = UpscalerColors.Text, fontWeight = FontWeight.Medium, fontSize = 13.sp)
                Text(stringResource(R.string.bubble_setting_text), color = UpscalerColors.Weak, fontSize = 11.sp, lineHeight = 15.sp)
            }
            Switch(
                checked = enabled,
                onCheckedChange = null,
                colors = SwitchDefaults.colors(checkedTrackColor = UpscalerColors.Accent),
            )
        }
    }

    if (explain) {
        AlertDialog(
            onDismissRequest = { explain = false },
            containerColor = UpscalerColors.Panel,
            title = { Text(stringResource(R.string.bubble_permission_title), fontSize = 16.sp) },
            text = { Text(stringResource(R.string.bubble_permission_text), fontSize = 13.sp) },
            confirmButton = {
                TextButton(onClick = {
                    explain = false
                    openSettings.launch(
                        Intent(Settings.ACTION_MANAGE_OVERLAY_PERMISSION, Uri.parse("package:${context.packageName}"))
                    )
                }) { Text(stringResource(R.string.bubble_permission_open)) }
            },
            dismissButton = {
                TextButton(onClick = { explain = false }) { Text(stringResource(R.string.bubble_permission_cancel)) }
            },
        )
    }
}
