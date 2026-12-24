package com.upscaler.companion.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.sp
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.bubble.BubbleService
import com.upscaler.companion.data.ShareTextParser
import kotlinx.coroutines.CompletableDeferred

/**
 * The sheet behind the floating bubble: the link just copied, ready to send. An activity of its
 * own task, so the app underneath stays the one the user was in.
 */
class BubbleActivity : ComponentActivity() {
    private var linkText by mutableStateOf("")
    private var clipboardRead = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val app = application as UpscalerApp
        savedInstanceState?.let {
            linkText = it.getString(KEY_LINK).orEmpty()
            clipboardRead = it.getBoolean(KEY_READ)
        }
        rehearsal?.opened?.complete(Unit)
        setContent {
            UpscalerTheme {
                val config by app.vault.config.collectAsState()
                val urls = remember(linkText) { ShareTextParser.extractUrls(linkText) }
                SendSheet(
                    app = app,
                    urls = urls,
                    uris = emptyList(),
                    onClose = { finish() },
                    linkField = { LinkField(linkText, onChange = { linkText = it }) },
                    openApp = if (config.isPaired) null else ::openMainApp,
                )
            }
        }
    }

    override fun onStart() {
        super.onStart()
        BubbleService.panelOpen.value = true
    }

    override fun onStop() {
        BubbleService.panelOpen.value = false
        super.onStop()
        // Left behind with Home, it would come back with the old link instead of the one just copied.
        if (!isChangingConfigurations) finish()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putString(KEY_LINK, linkText)
        outState.putBoolean(KEY_READ, clipboardRead)
    }

    /** Android lets an app read the clipboard only once its window has focus. */
    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || clipboardRead) return
        clipboardRead = true
        val clip = runCatching { getSystemService(ClipboardManager::class.java).primaryClip }.getOrNull()
        val found = when {
            clip == null -> Clip.EMPTY
            ShareTextParser.linksOnly(textOf(clip)).isEmpty() -> Clip.NO_LINK
            else -> Clip.LINK
        }
        (application as UpscalerApp).diag.add("Panel opened, clipboard: ${found.name.lowercase()}")
        rehearsal?.let {
            it.focused.complete(found)
            finish()
            return
        }
        if (clip == null) return
        if (linkText.isEmpty()) linkText = ShareTextParser.linksOnly(textOf(clip))
    }

    private fun textOf(clip: ClipData) = (0 until clip.itemCount).map { clip.getItemAt(it) }
        .joinToString("\n") { (it.text ?: it.uri ?: "").toString() }

    private fun openMainApp() {
        startActivity(Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        finish()
    }

    enum class Clip { LINK, NO_LINK, EMPTY }

    /** Set while the phone check opens the panel, which then only looks and closes again. */
    class Rehearsal(val opened: CompletableDeferred<Unit>, val focused: CompletableDeferred<Clip>)

    companion object {
        @Volatile
        var rehearsal: Rehearsal? = null

        private const val KEY_LINK = "link"
        private const val KEY_READ = "clipboard_read"
    }
}

@Composable
private fun LinkField(value: String, onChange: (String) -> Unit) {
    OutlinedTextField(
        value = value,
        onValueChange = onChange,
        modifier = Modifier.fillMaxWidth(),
        // The hint is the label, as a placeholder only shows once the field is tapped.
        label = {
            Text(
                text = stringResource(if (value.isEmpty()) R.string.bubble_no_link else R.string.bubble_link),
                fontFamily = FontFamily.Monospace,
                fontSize = 11.sp,
            )
        },
        trailingIcon = if (value.isEmpty()) {
            null
        } else {
            {
                IconButton(onClick = { onChange("") }) {
                    Icon(Icons.Default.Close, contentDescription = stringResource(R.string.bubble_clear), tint = UpscalerColors.Weak)
                }
            }
        },
        maxLines = 4,
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, keyboardType = KeyboardType.Uri),
        textStyle = TextStyle(fontFamily = FontFamily.Monospace, fontSize = 12.sp),
        shape = UpscalerRadii.Sharp,
        colors = OutlinedTextFieldDefaults.colors(
            focusedBorderColor = UpscalerColors.Accent,
            unfocusedBorderColor = UpscalerColors.Border,
            focusedContainerColor = UpscalerColors.Bg,
            unfocusedContainerColor = UpscalerColors.Bg,
            focusedTextColor = UpscalerColors.Text,
            unfocusedTextColor = UpscalerColors.Text,
            focusedLabelColor = UpscalerColors.Accent,
            unfocusedLabelColor = UpscalerColors.Weak,
            cursorColor = UpscalerColors.Accent,
        ),
    )
}
