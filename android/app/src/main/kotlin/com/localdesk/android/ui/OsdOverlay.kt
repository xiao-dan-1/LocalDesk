package com.localdesk.android.ui

import androidx.compose.foundation.layout.*
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import com.localdesk.android.Viewer

@Composable
fun OsdOverlay(viewer: Viewer, hud: Boolean) {
    val lines = buildList {
        if (viewer.status != "已连接") add(viewer.status)
        if (viewer.locked) add("主机已锁屏")
        viewer.blocked?.let { add("输入受阻 · $it") }
        if (hud) viewer.stats?.let {
            add("${viewer.width} × ${viewer.height}   RTT ${it.rttUs / 1000u} ms   已收 ${it.framesReceived} 帧   丢包 ${it.lostPackets}")
        }
    }
    if (lines.isNotEmpty()) Surface(
        color = MaterialTheme.colorScheme.surface.copy(alpha = .88f),
        shape = MaterialTheme.shapes.medium,
    ) {
        Text(lines.joinToString("\n"), Modifier.padding(10.dp), style = MaterialTheme.typography.labelMedium)
    }
}
