package com.upscaler.companion.ui

import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.dp

/**
 * M3 · Cold Steel + Signal Red industrial design tokens (1:1 parity with Windows desktop).
 */
object UpscalerColors {
    val Bg = Color(0xFF0F1012)
    val Panel = Color(0xFF16181B)
    val Surface = Panel
    val SurfaceAlt = Color(0xFF1E2125)
    val Divider = Color(0xFF2A2E34)
    val Border = Color(0xFF414750)
    val Text = Color(0xFFF0F2F5)
    val Weak = Color(0xFF8E959F)
    val Accent = Color(0xFFEF4444)
    val OnAccent = Color(0xFFFFFFFF)
    val AccentSoft = Color(0x28EF4444)
    val Good = Color(0xFF34D399)
    val Warn = Color(0xFFF59E0B)
    val Bad = Color(0xFFFB7185)
}

object UpscalerRadii {
    val Sharp = RoundedCornerShape(4.dp)
    val InnerSegment = RoundedCornerShape(3.dp)
    val SheetTop = RoundedCornerShape(topStart = 6.dp, topEnd = 6.dp)
}

private val DarkPalette = darkColorScheme(
    primary = UpscalerColors.Accent,
    onPrimary = UpscalerColors.OnAccent,
    secondary = UpscalerColors.SurfaceAlt,
    onSecondary = UpscalerColors.Text,
    background = UpscalerColors.Bg,
    onBackground = UpscalerColors.Text,
    surface = UpscalerColors.Surface,
    onSurface = UpscalerColors.Text,
    surfaceVariant = UpscalerColors.SurfaceAlt,
    onSurfaceVariant = UpscalerColors.Weak,
    outline = UpscalerColors.Border,
    outlineVariant = UpscalerColors.Divider,
    error = UpscalerColors.Bad,
    onError = UpscalerColors.Bg,
)

private val IndustrialShapes = Shapes(
    extraSmall = RoundedCornerShape(3.dp),
    small = RoundedCornerShape(4.dp),
    medium = RoundedCornerShape(4.dp),
    large = RoundedCornerShape(4.dp),
    extraLarge = RoundedCornerShape(6.dp),
)

@Composable
fun UpscalerTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = DarkPalette,
        shapes = IndustrialShapes,
        content = content,
    )
}
