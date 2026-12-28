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
        if (hud) viewer.stats?.let { stats ->
            val metrics = viewer.videoMetrics
            val fps = "%.1f".format(metrics?.renderedFps ?: 0f)
            val decode = "%.1f".format((metrics?.lastDecodeLatencyUs ?: 0L) / 1000.0)
            val rate = viewer.bitrateKbps?.let { "%.2f".format(it / 1000) } ?: "—"
            add("${viewer.width} × ${viewer.height} | 渲染 $fps FPS | 解码 $decode ms")
            add("RTT ${stats.rttUs / 1000u} ms | 码率 $rate Mbps | 丢包 ${stats.lostPackets}")
            add("慢消费丢帧 ${stats.ffiFramesDroppedSlowConsumer} | 解码重置 ${metrics?.decoderResets ?: 0}")
        }
    }
    if (lines.isNotEmpty()) {
        Surface(color = MaterialTheme.colorScheme.surface.copy(alpha = .88f), shape = MaterialTheme.shapes.medium) {
            Text(lines.joinToString("\n"), Modifier.padding(10.dp), style = MaterialTheme.typography.labelMedium)
        }
    }
}
