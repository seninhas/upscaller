package com.upscaler.companion.ui

import android.Manifest
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import com.upscaler.companion.work.GallerySaver

/**
 * Runs the first of what it is given once this app may save to the gallery, or the second if it may not. Android 8 and 9 want the user
 * asked for that; later ones let every app add its own files.
 */
@Composable
fun rememberGalleryAccess(): (save: () -> Unit, refused: () -> Unit) -> Unit {
    val context = LocalContext.current
    var waiting by remember { mutableStateOf<Pair<() -> Unit, () -> Unit>?>(null) }
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { allowed ->
        val then = waiting
        waiting = null
        if (allowed) {
            then?.first?.invoke()
        } else {
            then?.second?.invoke()
            Toast.makeText(context, "Nothing can be saved without that. You can allow Storage for this app in Android's settings.", Toast.LENGTH_LONG).show()
        }
    }
    return { save, refused ->
        if (GallerySaver.mayWrite(context)) {
            save()
        } else {
            waiting = save to refused
            ask.launch(Manifest.permission.WRITE_EXTERNAL_STORAGE)
        }
    }
}
