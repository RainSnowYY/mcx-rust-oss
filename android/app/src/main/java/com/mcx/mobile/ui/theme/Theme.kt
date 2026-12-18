package com.mcx.mobile.ui.theme

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

object McxColors {
    val BgDark = Color(0xFF0D1117)
    val CardDark = Color(0xFF161B22)
    val CardElevated = Color(0xFF1F2630)
    val Border = Color(0xFF30363D)
    val IceBlue = Color(0xFF63A8F8)
    val IceBlueDim = Color(0xFF1D3557)
    val YoloMagenta = Color(0xFFF778BA)
    val TextPrimary = Color(0xFFE6EDF3)
    val TextSecondary = Color(0xFF8B949E)
    val SuccessGreen = Color(0xFF3FB950)
    val WarnYellow = Color(0xFFD29922)
    val ErrorRed = Color(0xFFF85149)
    val DiffAddBg = Color(0xFF12261E)
    val DiffDelBg = Color(0xFF2D1619)
}

private val McxDarkColorScheme = darkColorScheme(
    primary = McxColors.IceBlue,
    onPrimary = Color(0xFF081421),
    secondary = McxColors.YoloMagenta,
    background = McxColors.BgDark,
    onBackground = McxColors.TextPrimary,
    surface = McxColors.CardDark,
    onSurface = McxColors.TextPrimary,
    surfaceVariant = McxColors.CardElevated,
    onSurfaceVariant = McxColors.TextSecondary,
    outline = McxColors.Border,
    error = McxColors.ErrorRed
)

@Composable
fun McxTheme(content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = McxDarkColorScheme,
        content = content
    )
}
