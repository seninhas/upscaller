package com.upscaler.companion.ui

import android.content.ActivityNotFoundException
import android.text.format.DateUtils
import android.widget.Toast
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.Parcel
import com.upscaler.companion.data.Received
import com.upscaler.companion.work.GallerySaver
import com.upscaler.companion.work.PostWorker

/** What the PC sent to this phone. */
internal fun LazyListScope.receivedItems(
    app: UpscalerApp,
    all: List<Received>,
    withGallery: (save: () -> Unit, refused: () -> Unit) -> Unit,
) {
    if (!GallerySaver.mayWrite(app)) {
        item(key = "received-allow") {
            UpscalerCard {
                Text("Files from your PC can be saved once you allow this app to use your storage.", color = UpscalerColors.Text, fontSize = 13.sp)
                CompactActionButton(label = "ALLOW", accent = true, onClick = { withGallery(app::receiveNow) {} })
            }
        }
    }
    if (all.isEmpty()) {
        item(key = "received-empty") {
            Text(
                text = "Nothing yet. In Officina on your PC, choose TO PHONE on a finished file, or drop files on the phone window.",
                color = UpscalerColors.Weak,
                fontSize = 13.sp,
                textAlign = TextAlign.Center,
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(28.dp),
            )
        }
        return
    }
    items(all, key = { "received-${it.key}" }) { ReceivedRow(app, it) }
    item(key = "received-clear") {
        CompactActionButton(label = "CLEAR LIST", accent = false, onClick = { app.prefs.forgetReceived() })
    }
}

@Composable
private fun ReceivedRow(app: UpscalerApp, item: Received) {
    val context = LocalContext.current
    val open = PostWorker.openIntent(item)
    UpscalerCard {
        Text(
            text = item.text ?: item.name,
            color = UpscalerColors.Text,
            fontSize = 14.sp,
            maxLines = 6,
            overflow = TextOverflow.Ellipsis,
        )
        val kind = when (item.kind) {
            Parcel.LINK -> "Link"
            Parcel.TEXT -> "Text"
            else -> "In " + GallerySaver.shelfOf(item.mime)
        }
        Text("$kind · ${since(item.atMs)}", color = UpscalerColors.Weak, fontSize = 12.sp)
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (open != null) {
                CompactActionButton(label = "OPEN", accent = true, onClick = {
                    try {
                        context.startActivity(open)
                    } catch (_: ActivityNotFoundException) {
                        Toast.makeText(context, "No app on this phone opens this.", Toast.LENGTH_LONG).show()
                    } catch (_: SecurityException) {
                        Toast.makeText(context, "The file is no longer there.", Toast.LENGTH_LONG).show()
                    }
                })
            }
            if (item.text != null) CompactActionButton(label = "COPY", accent = false, onClick = { PostWorker.copy(context, item) })
            CompactActionButton(label = "OFF THE LIST", accent = false, onClick = { app.prefs.forgetReceived(item.key) })
        }
    }
}

private fun since(atMs: Long): CharSequence =
    if (System.currentTimeMillis() - atMs < DateUtils.MINUTE_IN_MILLIS) "just now" else DateUtils.getRelativeTimeSpanString(atMs)
