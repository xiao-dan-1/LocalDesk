package com.localdesk.android.ui

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.*
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.localdesk.android.*
import com.localdesk.android.session.SavedHostEntry
import com.localdesk.android.session.resolveTarget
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
    val draft by model.connectDraft.collectAsStateWithLifecycle()
    var secret by remember { mutableStateOf("") }
    val clipboard = LocalClipboardManager.current
    val notice by model.importNotice.collectAsStateWithLifecycle()
    val error by model.importError.collectAsStateWithLifecycle()
    val revision by model.importRevision.collectAsStateWithLifecycle()
    val pending by model.pendingSecret.collectAsStateWithLifecycle()
    var consumed by remember { mutableLongStateOf(0L) }
    LaunchedEffect(revision, pending) {
        if (revision != consumed) {
            secret = model.consumePendingSecret().orEmpty()
            consumed = revision
        }
    }
    var confirm by remember { mutableStateOf<String?>(null) }
    val address = draft.address
    val alias = draft.alias
    val pin = draft.pin
    val tofu = draft.tofu
    val advanced = draft.advanced
    val target = resolveTarget(address, lobby.hosts.map { SavedHostEntry(it.address, it.alias) })
    val saved = lobby.hosts.find { it.address == target }
    val fingerprint = pin.trim().replace(":", "").lowercase()
    val invalidPin = fingerprint.isNotEmpty() && !fingerprint.matches(Regex("[0-9a-f]{64}"))
    val invalidToken = secret.any { it.isWhitespace() || it.isISOControl() }
    val blocked = lobby.error == FfiDisconnectKind.KNOWN_HOST_STORE
    val newHost = saved == null && fingerprint.isEmpty()

    val canConnect = consumed == revision && !blocked && !lobby.busy && target != null && !invalidPin && !invalidToken &&
        (!newHost || tofu) && (saved != null || secret.isNotEmpty())

    fun connect(host: SavedHost? = null) {
        val config = if (host != null) {
            FfiConnectConfig(host.address, null, null, null, false, true, FfiEncapsulation.ANNEX_B)
        } else {
            FfiConnectConfig(target ?: return, fingerprint.ifEmpty { null }, secret.ifEmpty { null },
                alias.trim().ifEmpty { null }, newHost && tofu, true, FfiEncapsulation.ANNEX_B)
        }
        secret = ""
        if (host != null) model.updateDraft(ConnectDraft(host.address, host.alias.orEmpty()))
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
                if (!blocked) OutlinedButton(onClick = { connect() }, enabled = canConnect) { Text("重试") }
            }
            OutlinedButton(onClick = { model.importPairingUri(clipboard.getText()?.text.orEmpty()) }) {
                Text("粘贴配对链接")
            }
            notice?.let { Text(it, color = MaterialTheme.colorScheme.primary) }
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            OutlinedTextField(address, {
                if (it.contains("localdesk://", ignoreCase = true)) {
                    model.importPairingUri(it)
                } else {
                    model.clearImportFeedback()
                    secret = ""
                    model.updateDraft(draft.copy(address = it, tofu = false))
                }
            }, Modifier.fillMaxWidth(),
                label = { Text("主机地址或别名") }, placeholder = { Text("192.168.1.10:9443") },
                isError = address.isNotBlank() && target == null,
                supportingText = { Text(if (saved != null) "已信任 · ${saved.fingerprint.take(16)}…" else "支持 IPv4、IPv6 或已保存别名，默认端口 9443") },
                singleLine = true, keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Text))
            OutlinedTextField(secret, { secret = it }, Modifier.fillMaxWidth(),
                label = { Text(if (saved == null) "配对口令" else "配对口令（留空复用）") },
                isError = invalidToken, singleLine = true, visualTransformation = PasswordVisualTransformation(),
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password))
            TextButton(onClick = { model.updateDraft(draft.copy(advanced = !advanced)) }) { Text(if (advanced) "收起高级设置" else "别名与指纹验证") }
            if (advanced || pin.isNotBlank()) {
                OutlinedTextField(alias, { model.updateDraft(draft.copy(alias = it)) }, Modifier.fillMaxWidth(), singleLine = true,
                    label = { Text("别名（可选）") })
                OutlinedTextField(pin, { model.updateDraft(draft.copy(pin = it, tofu = false)) }, Modifier.fillMaxWidth(), isError = invalidPin,
                    label = { Text("SHA-256 指纹（64 位十六进制）") })
            }
            if (newHost) Row(verticalAlignment = Alignment.CenterVertically) {
                Checkbox(tofu, { model.updateDraft(draft.copy(tofu = it)) })
                Text("信任首次连接的主机并保存指纹。请仅在可信网络中启用。", style = MaterialTheme.typography.bodyMedium)
            }
            Button(onClick = { connect() }, modifier = Modifier.fillMaxWidth().height(52.dp),
                enabled = canConnect) { Text("连接桌面") }

            if (lobby.hosts.isNotEmpty()) Text("已保存的主机", style = MaterialTheme.typography.titleMedium)
            lobby.hosts.forEach { host ->
                Card(Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(16.dp)) {
                        Text(host.alias ?: host.address, fontWeight = FontWeight.Bold)
                        Text("${host.address}  ·  ${host.fingerprint.take(16)}…", style = MaterialTheme.typography.bodySmall)
                        Row {
                            TextButton(onClick = { connect(host) }) { Text("连接") }
                            TextButton(onClick = {
                                model.updateDraft(ConnectDraft(host.address, host.alias.orEmpty()))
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
                    model.updateDraft(draft.copy(tofu = false))
                    if (host.isEmpty()) model.reset() else model.forget(host)
                }) { Text("确认删除") }
            },
            dismissButton = { TextButton(onClick = { confirm = null }) { Text("取消") } })
    }
}
