package com.localdesk.android.ui

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.*
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import com.localdesk.android.Viewer

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun MonitorSheet(state: Viewer, dismiss: () -> Unit, choose: (UInt) -> Unit) {
    ModalBottomSheet(onDismissRequest = dismiss) {
        Text("切换显示器", Modifier.padding(20.dp), style = MaterialTheme.typography.titleLarge)
        if (state.monitors.isEmpty()) Text("主机尚未提供显示器列表", Modifier.padding(20.dp))
        LazyColumn {
            items(state.monitors) { monitor ->
                TextButton(onClick = { choose(monitor.index); dismiss() }, modifier = Modifier.fillMaxWidth()) {
                    RadioButton(monitor.index == state.monitor, null)
                    Spacer(Modifier.width(10.dp))
                    Text("${monitor.name} · ${monitor.width} × ${monitor.height}")
                }
            }
        }
    }
}
