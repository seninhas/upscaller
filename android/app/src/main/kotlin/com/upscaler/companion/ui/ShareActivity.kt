package com.upscaler.companion.ui

import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.ShareTextParser

/**
 * Translucent Material 3 bottom-sheet proxy invoked from Android's Share Sheet
 * (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`).
 */
class ShareActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge(
            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
            SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
        )
        super.onCreate(savedInstanceState)
        val app = application as UpscalerApp
        val sharedUrls = extractSharedUrls(intent)
        val sharedUris = extractSharedUris(intent)

        if (sharedUrls.isEmpty() && sharedUris.isEmpty()) {
            Toast.makeText(this, "Nothing shareable found for Nuntius", Toast.LENGTH_SHORT).show()
            finish()
            return
        }

        setContent {
            UpscalerTheme {
                SendSheet(app = app, urls = sharedUrls, uris = sharedUris, onClose = { finish() })
            }
        }
    }

    private fun extractSharedUrls(intent: Intent?): List<String> {
        if (intent == null) return emptyList()
        if (intent.action == Intent.ACTION_SEND && intent.type == "text/plain") {
            return ShareTextParser.extractUrls(intent.getStringExtra(Intent.EXTRA_TEXT))
        }
        return emptyList()
    }

    private fun extractSharedUris(intent: Intent?): List<Uri> {
        if (intent == null) return emptyList()
        return when (intent.action) {
            Intent.ACTION_SEND -> {
                val uri = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableExtra(Intent.EXTRA_STREAM)
                }
                listOfNotNull(uri)
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                val list = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM)
                }
                list.orEmpty()
            }
            else -> emptyList()
        }
    }
}
