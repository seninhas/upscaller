package com.upscaler.companion.ui

import android.text.format.DateUtils
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CheckboxDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.BackupNote
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.PhoneGallery
import com.upscaler.companion.data.Shot
import com.upscaler.companion.work.BackupWorker
import java.time.LocalDate
import java.time.ZoneId

/** Turns the photo backup on or off. What to back up is asked first, with how much that is. */
@Composable
internal fun BackupSwitch(app: UpscalerApp) {
    val on by app.prefs.backup.collectAsState()
    val charging by app.prefs.backupCharging.collectAsState()
    val note by app.prefs.backupNote.collectAsState()
    var choosing by remember { mutableStateOf(false) }
    var found by remember { mutableStateOf<List<Shot>?>(null) }
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) {
        choosing = PhoneGallery.access(app) != PhoneGallery.Access.NONE
        if (!choosing) Toast.makeText(app, "Without that there is nothing to back up. You can allow Photos and videos for this app in Android's settings.", Toast.LENGTH_LONG).show()
    }
    LaunchedEffect(choosing) {
        found = if (choosing) runCatching { Shot.toSend(PhoneGallery.list(app), emptySet(), 0) }.getOrNull() else null
    }

    fun start(sinceSec: Long) {
        choosing = false
        app.prefs.startBackup(sinceSec)
        BackupWorker.schedule(app)
        BackupWorker.enqueue(app)
    }

    UpscalerSwitchRow(
        title = "Back up photos and videos",
        text = "Copies them to Pictures\\From phone on your PC, over Wi-Fi only. Nothing is ever deleted, on the phone or the PC.",
        checked = on || choosing,
        onChange = { want ->
            when {
                !want -> {
                    choosing = false
                    app.prefs.stopBackup()
                    BackupWorker.schedule(app)
                }
                // Asked every time: Android then also offers to choose more pictures.
                PhoneGallery.access(app) != PhoneGallery.Access.ALL -> ask.launch(PhoneGallery.permissions.toTypedArray())
                else -> choosing = true
            }
        },
    ) {
        if (choosing) {
            val all = found
            Text(
                if (all == null) "Looking at your gallery…" else "Which ones? There are ${count(all.size)} on this phone, ${Formatters.bytes(all.sumOf { it.bytes })}.",
                color = UpscalerColors.Text,
                fontSize = 12.sp,
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                CompactActionButton(label = "EVERYTHING", accent = true, onClick = { start(0) })
                CompactActionButton(label = "FROM TODAY", accent = false, onClick = { start(LocalDate.now().atStartOfDay(ZoneId.systemDefault()).toEpochSecond()) })
            }
        } else if (on) {
            Text(progress(note), color = UpscalerColors.Text, fontSize = 12.sp)
            note.problem?.let { Text(it, color = UpscalerColors.Warn, fontSize = 12.sp, lineHeight = 16.sp) }
            if (PhoneGallery.access(app) == PhoneGallery.Access.SOME) {
                Text("Only the pictures that you allowed this app to see are backed up.", color = UpscalerColors.Weak, fontSize = 11.sp, lineHeight = 15.sp)
            }
            Row(
                modifier = Modifier.fillMaxWidth().toggleable(
                    value = charging,
                    role = Role.Checkbox,
                    onValueChange = {
                        app.prefs.setBackupCharging(it)
                        BackupWorker.schedule(app)
                    },
                ),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Checkbox(checked = charging, onCheckedChange = null, colors = CheckboxDefaults.colors(checkedColor = UpscalerColors.Accent))
                Text("Only while charging", color = UpscalerColors.Text, fontSize = 12.sp)
            }
            CompactActionButton(label = "BACK UP NOW", accent = false, onClick = {
                BackupWorker.enqueue(app)
                Toast.makeText(app, if (charging) "It starts on Wi-Fi, while charging." else "It starts as soon as there is Wi-Fi.", Toast.LENGTH_SHORT).show()
            })
        }
    }
}

private fun count(n: Int) = if (n == 1) "1 picture or video" else "%,d pictures and videos".format(n)

private fun progress(note: BackupNote): String = buildString {
    append(count(note.done)).append(" backed up")
    if (note.left > 0) append(", %,d to go".format(note.left))
    append('.')
    if (note.refused > 0) append(" %,d couldn't be taken.".format(note.refused))
    if (note.left == 0 && System.currentTimeMillis() - note.finishedMs < DateUtils.MINUTE_IN_MILLIS) {
        append(" Up to date.")
    } else if (note.left == 0 && note.finishedMs > 0) {
        append(" Last look: ").append(DateUtils.getRelativeTimeSpanString(note.finishedMs, System.currentTimeMillis(), DateUtils.MINUTE_IN_MILLIS)).append('.')
    }
}
