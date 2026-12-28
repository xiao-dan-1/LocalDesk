package com.localdesk.android.ui

import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color

@Composable
fun LocalDeskTheme(content: @Composable () -> Unit) {
    MaterialTheme(colorScheme = darkColorScheme(
        primary = Color(0xff74e5c4),
        onPrimary = Color(0xff00382d),
        primaryContainer = Color(0xff144c43),
        onPrimaryContainer = Color(0xffadf5de),
        surface = Color(0xff10161e),
        surfaceVariant = Color(0xff24303d),
        background = Color(0xff10161e),
        onSurface = Color(0xffedf4fa),
        onSurfaceVariant = Color(0xffb2c1d1),
    )) {
        Surface(modifier = Modifier.fillMaxSize(), content = content)
    }
}
