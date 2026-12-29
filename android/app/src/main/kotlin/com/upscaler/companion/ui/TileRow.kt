package com.upscaler.companion.ui

import android.app.StatusBarManager
import android.content.ComponentName
import android.graphics.drawable.Icon
import android.os.Build
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.R
import com.upscaler.companion.bubble.SendTile

/** Says that there is a Quick Settings tile, and adds it where Android lets an app ask. */
@Composable
fun TileRow() {
    val context = LocalContext.current
    val canAsk = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
    Surface(modifier = Modifier.fillMaxWidth(), shape = UpscalerRadii.Sharp, color = UpscalerColors.Bg, border = BorderStroke(1.dp, UpscalerColors.Border)) {
        Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(stringResource(R.string.tile_setting), color = UpscalerColors.Text, fontWeight = FontWeight.Medium, fontSize = 13.sp)
                Text(
                    stringResource(if (canAsk) R.string.tile_setting_text else R.string.tile_setting_by_hand),
                    color = UpscalerColors.Weak, fontSize = 11.sp, lineHeight = 15.sp,
                )
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                val tileLabel = stringResource(R.string.tile_label)
                CompactActionButton(label = stringResource(R.string.tile_add), accent = false, onClick = {
                    context.getSystemService(StatusBarManager::class.java)?.requestAddTileService(
                        ComponentName(context, SendTile::class.java),
                        tileLabel,
                        Icon.createWithResource(context, R.drawable.ic_bubble),
                        context.mainExecutor,
                    ) {}
                })
            }
        }
    }
}
