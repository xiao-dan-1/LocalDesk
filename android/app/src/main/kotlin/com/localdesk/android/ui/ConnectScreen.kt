package com.localdesk.android.ui

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.*
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.localdesk.android.*
import com.localdesk.android.session.normalizeAddress
import uniffi.localdesk_ffi.*

internal fun errorText(error: FfiDisconnectKind) = when (error) {
    FfiDisconnectKind.AUTH_REJECTED -> "认证被拒绝，请核对配对口令和主机指纹。"
    FfiDisconnectKind.EVICTED_BY_TAKEOVER -> "另一台设备已接管会话，已停止重连。"
    FfiDisconnectKind.KNOWN_HOST_STORE -> "无法验证本机保存的主机信息。为保护已信任的指纹，连接已暂停。"
    FfiDisconnectKind.PROTOCOL_ERROR -> "视频解码或协议异常，请检查主机版本和设备解码能力。"
    FfiDisconnectKind.RECOVERABLE -> "连接中断，请检查主机地址和局域网后重试。"
    FfiDisconnectKind.LOCAL_CLOSE -> "已断开"
}

@Composable
fun ConnectScreen(model: LocalDeskViewModel) {
    val lobby by model.lobby.collectAsStateWithLifecycle()
    var address by remember { mutableStateOf("") }
    var alias by remember { mutableStateOf("") }
    var secret by remember { mutableStateOf("") }
    var pin by remember { mutableStateOf("") }
    var tofu by remember { mutableStateOf(false) }
    var advanced by remember { mutableStateOf(false) }
    var confirm by remember { mutableStateOf<String?>(null) }
    val target = normalizeAddress(address)
    val saved = lobby.hosts.find { it.address == target }
    val fingerprint = pin.trim().replace(":", "").lowercase()
    val invalidPin = fingerprint.isNotEmpty() && !fingerprint.matches(Regex("[0-9a-f]{64}"))
    val invalidToken = secret.any { it.isWhitespace() || it.isISOControl() }
    val blocked = lobby.error == FfiDisconnectKind.KNOWN_HOST_STORE
    val newHost = saved == null && fingerprint.isEmpty()

    fun connect(host: SavedHost? = null) {
        val config = if (host != null) {
            tofu = false
            FfiConnectConfig(host.address, null, null, null, false, true, FfiEncapsulation.ANNEX_B)
        } else {
            FfiConnectConfig(target ?: return, fingerprint.ifEmpty { null }, secret.ifEmpty { null },
                alias.trim().ifEmpty { null }, newHost && tofu, true, FfiEncapsulation.ANNEX_B)
        }
        secret = ""
        model.connect(config)
    }

    Box(Modifier.fillMaxSize().safeDrawingPadding().imePadding(), contentAlignment = Alignment.TopCenter) {
        Column(Modifier.widthIn(max = 560.dp).fillMaxWidth().verticalScroll(rememberScrollState())
            .padding(24.dp), verticalArrangement = Arrangement.spacedBy(14.dp)) {
            Spacer(Modifier.height(14.dp))
            Text("LocalDesk", style = MaterialTheme.typography.headlineLarge, fontWeight = FontWeight.Bold)
            Text("局域网远程桌面", color = MaterialTheme.colorScheme.primary)
            if (lobby.busy) LinearProgressIndicator(Modifier.fillMaxWidth())
            lobby.error?.let {
                Text(errorText(it), color = MaterialTheme.colorScheme.error)
                if (blocked) OutlinedButton(onClick = { confirm = "" }) { Text("重置信任记录") }
            }
            OutlinedTextField(address, { address = it; tofu = false }, Modifier.fillMaxWidth(),
                label = { Text("主机 IP 地址") }, placeholder = { Text("192.168.1.10:9876") },
                isError = address.isNotBlank() && target == null,
                supportingText = { Text(if (saved != null) "已信任 · ${saved.fingerprint.take(16)}…" else "支持 IPv4 和 IPv6，默认端口 9876") },
                singleLine = true, keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Ascii))
            OutlinedTextField(secret, { secret = it }, Modifier.fillMaxWidth(),
                label = { Text(if (saved == null) "配对口令" else "配对口令（留空复用）") },
                isError = invalidToken, singleLine = true, visualTransformation = PasswordVisualTransformation(),
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password))
            TextButton(onClick = { advanced = !advanced }) { Text(if (advanced) "收起高级设置" else "别名与指纹验证") }
            if (advanced || pin.isNotBlank()) {
                OutlinedTextField(alias, { alias = it }, Modifier.fillMaxWidth(), singleLine = true,
                    label = { Text("别名（可选）") })
                OutlinedTextField(pin, { pin = it; tofu = false }, Modifier.fillMaxWidth(), isError = invalidPin,
                    label = { Text("SHA-256 指纹（64 位十六进制）") })
            }
            if (newHost) Row(verticalAlignment = Alignment.CenterVertically) {
                Checkbox(tofu, { tofu = it })
                Text("信任首次连接的主机并保存指纹。请仅在可信网络中启用。", style = MaterialTheme.typography.bodyMedium)
            }
            Button(onClick = { connect() }, modifier = Modifier.fillMaxWidth().height(52.dp),
                enabled = !blocked && !lobby.busy && target != null && !invalidPin && !invalidToken &&
                    (!newHost || tofu) && (saved != null || secret.isNotEmpty())) { Text("连接桌面") }

            if (lobby.hosts.isNotEmpty()) Text("已保存的主机", style = MaterialTheme.typography.titleMedium)
            lobby.hosts.forEach { host ->
                Card(Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(16.dp)) {
                        Text(host.alias ?: host.address, fontWeight = FontWeight.Bold)
                        Text("${host.address}  ·  ${host.fingerprint.take(16)}…", style = MaterialTheme.typography.bodySmall)
                        Row {
                            TextButton(onClick = { connect(host) }) { Text("连接") }
                            TextButton(onClick = {
                                address = host.address
                                alias = host.alias.orEmpty()
                                tofu = false
                                pin = ""
                                secret = ""
                            }) { Text("填入") }
                            TextButton(onClick = { confirm = host.address }) { Text("忘记") }
                        }
                    }
                }
            }
        }
    }
    confirm?.let { host ->
        AlertDialog(onDismissRequest = { confirm = null },
            title = { Text(if (host.isEmpty()) "重置全部信任记录？" else "忘记 $host？") },
            text = { Text("将删除相应指纹和口令，下次连接需要重新配对。") },
            confirmButton = {
                TextButton(onClick = {
                    confirm = null
                    tofu = false
                    if (host.isEmpty()) model.reset() else model.forget(host)
                }) { Text("确认删除") }
            },
            dismissButton = { TextButton(onClick = { confirm = null }) { Text("取消") } })
    }
}
