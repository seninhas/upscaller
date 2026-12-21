package com.upscaler.companion.ui

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

object UpscalerColors {
    val Bg = Color(0xFF0E1015)
    val Sidebar = Color(0xFF13151C)
    val Surface = Color(0xFF181B23)
    val Raised = Color(0xFF20242E)
    val Border = Color(0xFF2A2F3C)
    val Text = Color(0xFFE6E8EE)
    val Weak = Color(0xFF8A92A6)
    val Accent = Color(0xFF7C6BFF)
    val AccentHi = Color(0xFF9688FF)
    val Good = Color(0xFF3FB97A)
    val Warn = Color(0xFFE5A443)
    val Bad = Color(0xFFEF5F5F)
}

private val DarkPalette = darkColorScheme(
    primary = UpscalerColors.Accent,
    onPrimary = Color.White,
    secondary = UpscalerColors.AccentHi,
    background = UpscalerColors.Bg,
    onBackground = UpscalerColors.Text,
    surface = UpscalerColors.Surface,
    onSurface = UpscalerColors.Text,
    surfaceVariant = UpscalerColors.Raised,
    onSurfaceVariant = UpscalerColors.Weak,
    outline = UpscalerColors.Border,
    error = UpscalerColors.Bad,
)

@Composable
fun UpscalerTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = DarkPalette,
        content = content
    )
}
