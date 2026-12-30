package com.upscaler.companion.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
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
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.upscaler.companion.R
import com.upscaler.companion.UpscalerApp
import com.upscaler.companion.data.DiscoveredPc
import com.upscaler.companion.data.Formatters
import com.upscaler.companion.data.LanGuard
import com.upscaler.companion.data.PcHealth
import com.upscaler.companion.data.ServerConfig
import com.upscaler.companion.work.IngestWorker
import kotlinx.coroutines.launch

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
internal fun PcTelemetrySheet(
    app: UpscalerApp,
    config: ServerConfig,
    health: PcHealth?,
    online: Boolean,
    discovered: List<DiscoveredPc>,
    initialManualExpanded: Boolean,
    note: String?,
    onNoteChange: (String?) -> Unit,
    onScanQr: () -> Unit,
    onOpenCheck: () -> Unit,
    onDismiss: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)

    var host by rememberSaveable(config.host) { mutableStateOf(config.host) }
    var port by rememberSaveable(config.port) { mutableStateOf(config.port.toString()) }
    var token by rememberSaveable(config.token) { mutableStateOf(config.token) }
    var showToken by rememberSaveable { mutableStateOf(false) }
    var showManual by rememberSaveable(config.isPaired, initialManualExpanded) {
        mutableStateOf(!config.isPaired || initialManualExpanded)
    }
    var updatingYtdlp by remember { mutableStateOf(false) }
    var confirmUnpair by remember { mutableStateOf(false) }

    if (confirmUnpair) {
        ConfirmActionDialog(
            title = "UNPAIR PC?",
            message = "Remove saved credentials for ${config.pcName}? Pending items stay staged offline.",
            confirmLabel = "UNPAIR",
            onConfirm = {
                confirmUnpair = false
                app.vault.clearPairing()
                app.prefs.forgetPc()
                app.router.invalidate()
                onNoteChange("UNPAIRED")
            },
            onDismiss = { confirmUnpair = false },
        )
    }

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        shape = UpscalerRadii.SheetTop,
        containerColor = UpscalerColors.Panel,
        contentColor = UpscalerColors.Text,
        scrimColor = Color(0xB3000000),
        dragHandle = {
            Column(
                modifier = Modifier.fillMaxWidth(),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Border)
                Spacer(Modifier.height(10.dp))
                Box(
                    modifier = Modifier
                        .width(36.dp)
                        .height(3.dp)
                        .clip(RoundedCornerShape(2.dp))
                        .background(UpscalerColors.Border)
                )
                Spacer(Modifier.height(6.dp))
            }
        },
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .navigationBarsPadding()
                .imePadding()
                .padding(horizontal = 16.dp, vertical = 6.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            // Header: hostname + host:port + ONLINE/OFFLINE tag
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    Text(
                        text = health?.hostName ?: config.pcName,
                        color = UpscalerColors.Text,
                        fontWeight = FontWeight.Bold,
                        fontSize = 16.sp,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = if (config.isPaired) {
                            buildString {
                                append("${app.router.currentHost(config)}:${config.port}")
                                if (config.usesTls) append(" · TLS 1.3")
                                if (!config.tailscaleHost.isNullOrBlank()) append(" · TS")
                            }
                        } else {
                            "NO LAN TARGET"
                        },
                        color = UpscalerColors.Weak,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                    )
                }
                StatusTag(
                    text = if (online) "ONLINE" else "OFFLINE",
                    color = if (online) UpscalerColors.Good else UpscalerColors.Weak,
                    dot = true,
                )
            }

            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Divider)

            // Telemetry strip + hardware tags
            if (health != null) {
                val telemetryLine = buildList {
                    if (health.gpu.isNotBlank()) add(health.gpu)
                    health.freeDownloadBytes?.let { add("${Formatters.bytes(it)} FREE") }
                }.joinToString(" · ")
                if (telemetryLine.isNotBlank()) {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(UpscalerRadii.Sharp)
                            .background(UpscalerColors.Bg)
                            .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                            .padding(horizontal = 10.dp, vertical = 8.dp),
                    ) {
                        Text(
                            text = telemetryLine,
                            color = UpscalerColors.Text,
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.sp,
                        )
                    }
                }

                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    health.aiEngine?.takeIf { it.isNotBlank() }?.let { engine ->
                        StatusTag(text = engine.uppercase(), color = UpscalerColors.Accent)
                    }
                    if (health.hasNvenc) {
                        StatusTag(text = "NVENC", color = UpscalerColors.Good)
                    }
                    StatusTag(
                        text = "YT-DLP",
                        color = if (health.ytdlpReady) UpscalerColors.Good else UpscalerColors.Weak,
                    )
                    StatusTag(
                        text = "DENO",
                        color = if (health.denoReady) UpscalerColors.Good else UpscalerColors.Weak,
                    )
                    StatusTag(
                        text = "COMFYUI",
                        color = if (health.comfyReady) UpscalerColors.Good else UpscalerColors.Weak,
                    )
                }
            } else {
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(UpscalerRadii.Sharp)
                        .background(UpscalerColors.Bg)
                        .border(1.dp, UpscalerColors.Divider, UpscalerRadii.Sharp)
                        .padding(horizontal = 10.dp, vertical = 8.dp),
                ) {
                    Text(
                        text = "HOST UNREACHABLE · OPEN OFFICINA ON WINDOWS LAN",
                        color = UpscalerColors.Weak,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 10.sp,
                    )
                }
            }

            // Discovered LAN PCs (mDNS / NSD)
            if (discovered.isNotEmpty()) {
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Icon(
                            painter = painterResource(R.drawable.ic_wifi),
                            contentDescription = null,
                            tint = UpscalerColors.Good,
                            modifier = Modifier.size(14.dp),
                        )
                        SectionHeader("LAN DISCOVERED [${discovered.size}]")
                    }
                    discovered.forEach { pc ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .clip(UpscalerRadii.Sharp)
                                .background(UpscalerColors.Bg)
                                .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                                .padding(horizontal = 10.dp, vertical = 7.dp),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                Text(
                                    text = pc.name,
                                    color = UpscalerColors.Text,
                                    fontWeight = FontWeight.Medium,
                                    fontSize = 13.sp,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                Text(
                                    text = "${pc.host}:${pc.port}",
                                    color = UpscalerColors.Weak,
                                    fontFamily = FontFamily.Monospace,
                                    fontSize = 10.sp,
                                )
                            }
                            CompactActionButton(
                                label = "USE IP",
                                accent = false,
                                onClick = {
                                    host = pc.host
                                    port = pc.port.toString()
                                    if (config.token.isNotEmpty()) {
                                        app.vault.save(config.copy(lanHost = pc.host, port = pc.port, pcName = pc.name))
                                        IngestWorker.enqueue(context)
                                        onNoteChange("UPDATED HOST · ${pc.host}:${pc.port}")
                                    } else {
                                        showManual = true
                                    }
                                },
                            )
                        }
                    }
                }
            }

            // 2-column action row: SCAN QR + UPD YT-DLP
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Button(
                    modifier = Modifier.weight(1f).height(40.dp),
                    shape = UpscalerRadii.Sharp,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = UpscalerColors.Accent,
                        contentColor = UpscalerColors.OnAccent,
                    ),
                    contentPadding = PaddingValues(horizontal = 10.dp),
                    onClick = onScanQr,
                ) {
                    Icon(
                        painter = painterResource(R.drawable.ic_qr_code_scanner),
                        contentDescription = null,
                        modifier = Modifier.size(16.dp),
                    )
                    Spacer(Modifier.width(6.dp))
                    Text(
                        text = "SCAN QR",
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.Bold,
                    )
                }
                OutlinedButton(
                    modifier = Modifier.weight(1f).height(40.dp),
                    shape = UpscalerRadii.Sharp,
                    border = BorderStroke(
                        1.dp,
                        if (online && !updatingYtdlp) UpscalerColors.Border else UpscalerColors.Divider,
                    ),
                    colors = ButtonDefaults.outlinedButtonColors(
                        containerColor = UpscalerColors.SurfaceAlt,
                        contentColor = UpscalerColors.Text,
                        disabledContainerColor = UpscalerColors.SurfaceAlt,
                        disabledContentColor = UpscalerColors.Weak,
                    ),
                    enabled = online && !updatingYtdlp,
                    contentPadding = PaddingValues(horizontal = 10.dp),
                    onClick = {
                        updatingYtdlp = true
                        onNoteChange("UPDATING YT-DLP…")
                        scope.launch {
                            val res = runCatching { app.api.updateYtdlp(config) }.getOrElse { it.message ?: "Update failed" }
                            onNoteChange(res)
                            updatingYtdlp = false
                        }
                    },
                ) {
                    Text(
                        text = if (updatingYtdlp) "UPDATING…" else "UPD YT-DLP",
                        fontFamily = FontFamily.Monospace,
                        fontSize = 11.sp,
                        fontWeight = FontWeight.SemiBold,
                    )
                }
            }

            // Feedback line
            note?.takeIf { it.isNotBlank() }?.let { msg ->
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(UpscalerRadii.Sharp)
                        .background(UpscalerColors.Bg)
                        .border(1.dp, UpscalerColors.Border, UpscalerRadii.Sharp)
                        .padding(horizontal = 10.dp, vertical = 7.dp),
                ) {
                    Text(
                        text = msg,
                        color = UpscalerColors.Text,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 10.sp,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }

            PcSwitches(app)
            TileRow()
            OutlinedButton(
                modifier = Modifier.fillMaxWidth().height(40.dp),
                shape = UpscalerRadii.Sharp,
                border = BorderStroke(1.dp, UpscalerColors.Border),
                colors = ButtonDefaults.outlinedButtonColors(
                    containerColor = UpscalerColors.SurfaceAlt,
                    contentColor = UpscalerColors.Text,
                ),
                onClick = {
                    onDismiss()
                    onOpenCheck()
                },
            ) {
                Text(
                    text = stringResource(R.string.check_open),
                    fontFamily = FontFamily.Monospace,
                    fontSize = 11.sp,
                    fontWeight = FontWeight.SemiBold,
                )
            }

            // Collapsible MANUAL LAN CONFIG accordion
            Surface(
                modifier = Modifier.fillMaxWidth(),
                shape = UpscalerRadii.Sharp,
                color = UpscalerColors.Bg,
                border = BorderStroke(1.dp, UpscalerColors.Border),
            ) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { showManual = !showManual }
                            .padding(horizontal = 12.dp, vertical = 10.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        SectionHeader("MANUAL LAN CONFIG", color = UpscalerColors.Text)
                        Icon(
                            painter = painterResource(if (showManual) R.drawable.ic_expand_less else R.drawable.ic_expand_more),
                            contentDescription = if (showManual) "Collapse manual config" else "Expand manual config",
                            tint = UpscalerColors.Weak,
                            modifier = Modifier.size(18.dp),
                        )
                    }

                    AnimatedVisibility(visible = showManual) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .padding(start = 12.dp, end = 12.dp, bottom = 12.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            HorizontalDivider(thickness = 1.dp, color = UpscalerColors.Divider)
                            val fieldColors = upscalerTextFieldColors(containerColor = UpscalerColors.Panel)
                            val monoStyle = TextStyle(
                                fontFamily = FontFamily.Monospace,
                                fontSize = 12.sp,
                            )
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                OutlinedTextField(
                                    value = host,
                                    onValueChange = { host = it },
                                    label = { Text("HOST IP", fontFamily = FontFamily.Monospace, fontSize = 10.sp) },
                                    singleLine = true,
                                    textStyle = monoStyle,
                                    shape = UpscalerRadii.Sharp,
                                    colors = fieldColors,
                                    modifier = Modifier.weight(2f),
                                )
                                OutlinedTextField(
                                    value = port,
                                    onValueChange = { port = it },
                                    label = { Text("PORT", fontFamily = FontFamily.Monospace, fontSize = 10.sp) },
                                    singleLine = true,
                                    textStyle = monoStyle,
                                    shape = UpscalerRadii.Sharp,
                                    colors = fieldColors,
                                    modifier = Modifier.weight(1f),
                                )
                            }
                            OutlinedTextField(
                                value = token,
                                onValueChange = { token = it },
                                label = { Text("BEARER TOKEN", fontFamily = FontFamily.Monospace, fontSize = 10.sp) },
                                singleLine = true,
                                textStyle = monoStyle,
                                shape = UpscalerRadii.Sharp,
                                colors = fieldColors,
                                visualTransformation = if (showToken) VisualTransformation.None else PasswordVisualTransformation(),
                                trailingIcon = {
                                    IconButton(onClick = { showToken = !showToken }) {
                                        Icon(
                                            painter = painterResource(if (showToken) R.drawable.ic_visibility_off else R.drawable.ic_visibility),
                                            contentDescription = "Toggle token visibility",
                                            tint = UpscalerColors.Weak,
                                        )
                                    }
                                },
                                modifier = Modifier.fillMaxWidth(),
                            )
                            Row(
                                modifier = Modifier.fillMaxWidth(),
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Button(
                                    modifier = Modifier.weight(1f).height(38.dp),
                                    shape = UpscalerRadii.Sharp,
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = UpscalerColors.Accent,
                                        contentColor = UpscalerColors.OnAccent,
                                    ),
                                    onClick = {
                                        when (val validated = validateAndBuildManualConfig(config, host, port, token)) {
                                            is ManualConfigValidation.Invalid -> {
                                                onNoteChange(validated.message)
                                            }
                                            is ManualConfigValidation.Valid -> {
                                                app.pairWith(validated.config)
                                                onNoteChange("SAVED · ${validated.config.lanHost}:${validated.config.port}")
                                                showManual = false
                                            }
                                        }
                                    },
                                ) {
                                    Text(
                                        text = "SAVE",
                                        fontFamily = FontFamily.Monospace,
                                        fontSize = 11.sp,
                                        fontWeight = FontWeight.Bold,
                                    )
                                }
                                if (config.isPaired) {
                                    OutlinedButton(
                                        modifier = Modifier.weight(1f).height(38.dp),
                                        shape = UpscalerRadii.Sharp,
                                        border = BorderStroke(1.dp, UpscalerColors.Bad.copy(alpha = 0.65f)),
                                        colors = ButtonDefaults.outlinedButtonColors(
                                            containerColor = UpscalerColors.SurfaceAlt,
                                            contentColor = UpscalerColors.Bad,
                                        ),
                                        onClick = { confirmUnpair = true },
                                    ) {
                                        Text(
                                            text = "UNPAIR",
                                            fontFamily = FontFamily.Monospace,
                                            fontSize = 11.sp,
                                            fontWeight = FontWeight.SemiBold,
                                        )
                                    }
                                }
                            }
                        }
                    }
                }
            }

            Spacer(Modifier.height(6.dp))
        }
    }
}

internal sealed class ManualConfigValidation {
    data class Valid(val config: ServerConfig) : ManualConfigValidation()
    data class Invalid(val message: String) : ManualConfigValidation()
}

/**
 * Validates manual LAN pairing parameters (`RFC-1918` / private LAN host, port `1..65535`,
 * token `>= 16` chars) and clears stale `spkiSha256` / `tailscaleHost` whenever switching hosts
 * or credentials so old TOFU pins never block a newly targeted PC.
 */
internal fun validateAndBuildManualConfig(
    current: ServerConfig,
    hostInput: String,
    portInput: String,
    tokenInput: String,
): ManualConfigValidation {
    val cleanHost = hostInput.trim()
    if (!LanGuard.isPrivateLanHost(cleanHost)) {
        return ManualConfigValidation.Invalid("PRIVATE LAN IPS ONLY (RFC-1918)")
    }
    val parsedPort = portInput.trim().toIntOrNull()
    if (parsedPort == null || parsedPort !in 1..65535) {
        return ManualConfigValidation.Invalid("PORT MUST BE 1–65535")
    }
    val cleanToken = tokenInput.trim()
    if (cleanToken.length < 16) {
        return ManualConfigValidation.Invalid("TOKEN MUST BE AT LEAST 16 CHARACTERS")
    }
    val switchedTarget = cleanHost != current.lanHost.trim() || cleanToken != current.token.trim()
    val updated = current.copy(
        lanHost = cleanHost,
        port = parsedPort,
        token = cleanToken,
        spkiSha256 = if (switchedTarget) null else current.spkiSha256,
        tailscaleHost = if (switchedTarget) null else current.tailscaleHost,
    )
    return ManualConfigValidation.Valid(updated)
}
