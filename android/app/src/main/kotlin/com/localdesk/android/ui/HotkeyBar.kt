package com.localdesk.android.ui

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import com.localdesk.android.Desktop

private val keys = listOf(
    "Esc" to "Escape", "Tab" to "Tab", "Ctrl" to "ControlLeft", "Alt" to "AltLeft",
    "Shift" to "ShiftLeft", "Win" to "MetaLeft", "Del" to "Delete", "⌫" to "Backspace",
    "Enter" to "Enter", "←" to "ArrowLeft", "↑" to "ArrowUp", "↓" to "ArrowDown", "→" to "ArrowRight",
) + (1..12).map { "F$it" to "F$it" }

@Composable
fun HotkeyBar(desktop: Desktop, sticky: Set<String>) {
    Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        keys.forEach { (label, code) ->
            FilterChip(code in sticky, { desktop.shortcut(code) }, { Text(label) })
        }
        AssistChip({ desktop.shortcut("KeyC", "ControlLeft") }, { Text("Ctrl+C") })
        AssistChip({ desktop.shortcut("KeyV", "ControlLeft") }, { Text("Ctrl+V") })
        AssistChip({ desktop.shortcut("Tab", "AltLeft") }, { Text("Alt+Tab") })
    }
}
