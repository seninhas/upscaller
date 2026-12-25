package com.upscaler.companion.ui

import android.net.Uri
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil.compose.AsyncImage
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.IngestMode
import com.upscaler.companion.data.MakeRequest
import com.upscaler.companion.data.MediaStager
import com.upscaler.companion.data.PictureShape
import com.upscaler.companion.data.Wish
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch

/** Asks the PC for a picture: from a description, or a photo with something changed. */
class CreateActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            UpscalerTheme { CreateScreen(application as UpscalerApp, onBack = ::finish) }
        }
    }
}

/** As many characters as the PC takes (`MAX_PROMPT` in make.rs). */
private const val MAX_PROMPT = 4000

@Composable
private fun CreateScreen(app: UpscalerApp, onBack: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var fromPhoto by rememberSaveable { mutableStateOf(false) }
    var prompt by rememberSaveable { mutableStateOf("") }
    var shape by rememberSaveable { mutableStateOf(PictureShape.SQUARE) }
    var best by rememberSaveable { mutableStateOf(false) }
    var photo by rememberSaveable { mutableStateOf<Uri?>(null) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    val pick = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { if (it != null) photo = it }

    fun choosePhoto() = pick.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))

    fun send() {
        busy = true
        error = null
        scope.launch {
            try {
                val staged = photo?.takeIf { fromPhoto }?.let { MediaStager.stageUri(context, it, IngestMode.QUEUE, Wish()) }
                app.queueMake(MakeRequest(prompt.trim(), shape, best), staged)
                Toast.makeText(context, "Sent to ${app.vault.current().pcName}", Toast.LENGTH_SHORT).show()
                onBack()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                error = e.message ?: "That didn't work"
                busy = false
            }
        }
    }

    Scaffold(
        containerColor = UpscalerColors.Bg,
        topBar = {
            Surface(color = UpscalerColors.Panel) {
                Column(Modifier.fillMaxWidth().statusBarsPadding()) {
                    Row(Modifier.fillMaxWidth().height(54.dp).padding(end = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                        IconButton(onClick = onBack) {
                            Icon(Icons.AutoMirrored.Filled.ArrowBack, contentDescription = "Back", tint = UpscalerColors.Text)
                        }
                        Text("Create", color = UpscalerColors.Text, fontWeight = FontWeight.Bold, fontSize = 16.sp)
                    }
                    HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
                }
            }
        },
    ) { pad ->
        Column(
            Modifier.fillMaxSize().padding(pad).imePadding().verticalScroll(rememberScrollState()).padding(14.dp).navigationBarsPadding(),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Segments(listOf(false to "FROM A DESCRIPTION", true to "CHANGE A PHOTO"), fromPhoto) { fromPhoto = it }

            if (fromPhoto) {
                val chosen = photo
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(min = 150.dp, max = 300.dp)
                        .clip(UpscalerRadii.Sharp)
                        .background(UpscalerColors.Panel)
                        .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                        .clickable(enabled = !busy, role = Role.Button, onClickLabel = "Choose a photo") { choosePhoto() },
                    contentAlignment = Alignment.Center,
                ) {
                    if (chosen == null) {
                        Text("CHOOSE A PHOTO", color = UpscalerColors.Text, fontFamily = FontFamily.Monospace, fontWeight = FontWeight.SemiBold, fontSize = 12.sp)
                    } else {
                        AsyncImage(model = chosen, contentDescription = "The photo to change. Tap to choose another", contentScale = ContentScale.Fit, modifier = Modifier.fillMaxWidth())
                    }
                }
            }

            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                SectionHeader(if (fromPhoto) "WHAT SHOULD CHANGE?" else "WHAT DO YOU WANT TO SEE?")
                OutlinedTextField(
                    value = prompt,
                    onValueChange = { prompt = it.take(MAX_PROMPT) },
                    enabled = !busy,
                    minLines = 4,
                    maxLines = 10,
                    placeholder = {
                        Text(
                            if (fromPhoto) "Make it a snowy winter evening" else "A small red lighthouse on a cliff at dusk, waves below",
                            color = UpscalerColors.Weak,
                            fontSize = 14.sp,
                        )
                    },
                    textStyle = TextStyle(color = UpscalerColors.Text, fontSize = 15.sp),
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
                    shape = UpscalerRadii.Sharp,
                    colors = OutlinedTextFieldDefaults.colors(
                        focusedBorderColor = UpscalerColors.Accent,
                        unfocusedBorderColor = UpscalerColors.Border,
                        cursorColor = UpscalerColors.Accent,
                        focusedContainerColor = UpscalerColors.Panel,
                        unfocusedContainerColor = UpscalerColors.Panel,
                    ),
                    modifier = Modifier.fillMaxWidth(),
                )
            }

            if (!fromPhoto) {
                ChoiceButton("SHAPE · ${shape.label.uppercase()}", PictureShape.entries, shape, PictureShape::label, usual = shape == PictureShape.SQUARE, modifier = Modifier.fillMaxWidth()) { shape = it }
            }
            Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Segments(listOf(false to "FAST", true to "BEST"), best) { best = it }
                Text(
                    if (best) "Takes several times as long, for a little more detail." else "Good for most pictures.",
                    color = UpscalerColors.Weak,
                    fontSize = 12.sp,
                )
            }

            error?.let { Text(it, color = UpscalerColors.Bad, fontSize = 13.sp) }
            Button(
                onClick = ::send,
                enabled = !busy && prompt.isNotBlank() && (!fromPhoto || photo != null),
                shape = UpscalerRadii.Sharp,
                colors = ButtonDefaults.buttonColors(
                    containerColor = UpscalerColors.Accent,
                    contentColor = UpscalerColors.OnAccent,
                    disabledContainerColor = UpscalerColors.AccentSoft,
                    disabledContentColor = UpscalerColors.Weak,
                ),
                modifier = Modifier.fillMaxWidth().height(46.dp),
            ) {
                Text(if (busy) "ONE MOMENT…" else "CREATE", fontFamily = FontFamily.Monospace, fontWeight = FontWeight.Bold, fontSize = 13.sp)
            }
            Text(
                "Your PC makes it with Cubiculum. You get a notification when it is ready, and it is then in your Library.",
                color = UpscalerColors.Weak,
                fontSize = 12.sp,
                lineHeight = 16.sp,
            )
        }
    }
}
