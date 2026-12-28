package com.localdesk.android.ui

import android.content.Context
import android.view.Gravity
import android.view.View
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.ViewConfiguration
import android.view.Window
import android.widget.FrameLayout
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.*
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.Alignment
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.*
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import android.view.WindowManager
import androidx.lifecycle.*
import androidx.lifecycle.compose.*
import com.localdesk.android.*
import com.localdesk.android.input.*
import com.localdesk.android.video.AndroidOutputSurface
import kotlin.math.roundToInt

@Composable
fun ViewerScreen(desktop: Desktop, window: Window, disconnect: () -> Unit) {
    val state by desktop.state.collectAsStateWithLifecycle()
    var hud by remember { mutableStateOf(false) }
    var monitors by remember { mutableStateOf(false) }
    var ime by remember { mutableStateOf(false) }
    BackHandler { if (ime) ime = false else desktop.tools() }
    DisposableEffect(window) {
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        val bars = WindowCompat.getInsetsController(window, window.decorView)
        val original = bars.systemBarsBehavior
        bars.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        bars.hide(WindowInsetsCompat.Type.systemBars())
        onDispose {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            bars.systemBarsBehavior = original
            bars.show(WindowInsetsCompat.Type.systemBars())
        }
    }
    if (state.sync) ClipboardSync(desktop)
    Box(Modifier.fillMaxSize().background(Color.Black)) {
        VideoSurface(desktop, state)
        Column(Modifier.safeDrawingPadding().padding(12.dp)) {
            OsdOverlay(state, hud)
        }
        if (state.status != "已连接") {
            Surface(Modifier.align(Alignment.Center), shape = MaterialTheme.shapes.large, color = MaterialTheme.colorScheme.surface.copy(alpha = .94f)) {
                Column(Modifier.padding(20.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                    Text(state.status, style = MaterialTheme.typography.titleMedium)
                    Row {
                        if (state.reconnecting) {
                            TextButton(onClick = { desktop.reconnectNow() }) { Text("立即重连") }
                        }
                        TextButton(onClick = disconnect) { Text("断开") }
                    }
                }
            }
        }
        Column(Modifier.align(Alignment.BottomCenter).safeDrawingPadding().imePadding().padding(10.dp),
            horizontalAlignment = Alignment.CenterHorizontally) {
            if (state.paste) Button(onClick = { desktop.shortcut("KeyV", "ControlLeft") }) {
                Text("文字已发送到剪贴板 · 粘贴")
            }
            if (ime) TextBridge(desktop) { ime = false }
            Surface(shape = MaterialTheme.shapes.large, color = MaterialTheme.colorScheme.surface.copy(alpha = .94f)) {
                if (state.tools) Column(Modifier.padding(horizontal = 10.dp)) {
                    Row(Modifier.horizontalScroll(rememberScrollState()), verticalAlignment = Alignment.CenterVertically) {
                        TextButton(onClick = desktop::tools) { Text("收起 · ${state.status}") }
                        TextButton(onClick = disconnect) { Text("断开", color = MaterialTheme.colorScheme.error) }
                        TextButton(onClick = desktop::changeMode) {
                            Text(if (state.mode == TouchMode.TRACKPAD) "触控板" else "直接触摸")
                        }
                        TextButton(onClick = { ime = !ime }) { Text("键盘") }
                        TextButton(onClick = { hud = !hud }) { Text(if (hud) "隐藏统计" else "延迟统计") }
                        TextButton(onClick = { monitors = true }) { Text("显示器") }
                        TextButton(onClick = {
                            val options = TrackpadSensitivity.entries
                            desktop.setSensitivity(options[(state.sensitivity.ordinal + 1) % options.size])
                        }) { Text("灵敏度 · ${state.sensitivity.label}") }
                        TextButton(onClick = desktop::sync) { Text(if (state.sync) "剪贴板同步 · 开" else "剪贴板同步 · 关") }
                        TextButton(onClick = desktop::refreshFrame) { Text("刷新 IDR") }
                    }
                    HotkeyBar(desktop, state.sticky)
                } else TextButton(onClick = desktop::tools) { Text("展开控制条") }
            }
        }
    }
    if (monitors) MonitorSheet(state, { monitors = false }, desktop::monitor)
}

@Composable
private fun TextBridge(desktop: Desktop, dismiss: () -> Unit) {
    var text by remember { mutableStateOf("") }
    fun send() {
        desktop.commit(text)
        text = ""
    }
    Surface(shape = MaterialTheme.shapes.medium) {
        Row(Modifier.padding(6.dp), verticalAlignment = Alignment.CenterVertically) {
            OutlinedTextField(text, { text = it }, Modifier.weight(1f), singleLine = true,
                placeholder = { Text("输入文字，中文通过剪贴板发送") },
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                keyboardActions = KeyboardActions(onSend = { send() }))
            TextButton(onClick = ::send, enabled = text.isNotEmpty()) { Text("发送") }
            TextButton(onClick = dismiss) { Text("关闭") }
        }
    }
}

@Composable
private fun ClipboardSync(desktop: Desktop) {
    val owner = LocalLifecycleOwner.current
    val context = LocalContext.current
    LaunchedEffect(owner, desktop) {
        owner.lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            val bridge = AndroidClipboardBridge(context, this, desktop::sendClip)
            bridge.start()
            try { desktop.clipboardUpdates.collect(bridge::receive) } finally { bridge.stop() }
        }
    }
}

@Composable
private fun VideoSurface(desktop: Desktop, state: Viewer) {
    var size by remember { mutableStateOf(IntSize.Zero) }
    Box(Modifier.fillMaxSize().onSizeChanged { size = it }) {
        if (size.width == 0 || size.height == 0) return@Box
        val viewport = remember(size, state.width, state.height) {
            ViewportTransform(size.width, size.height, state.width, state.height)
        }
        val context = LocalContext.current
        val touch = remember(desktop, viewport) {
            TouchGestureController(viewport, desktop, ViewConfiguration.get(context).scaledTouchSlop.toFloat(),
                density = context.resources.displayMetrics.density, onGesture = desktop::onGesture,
                toggleBar = desktop::tools)
        }
        DisposableEffect(touch) {
            touch.mode = state.mode
            touch.sensitivity = state.sensitivity
            touch.cursor = desktop.cursor.value.point
            desktop.gestures = touch
            onDispose {
                if (desktop.gestures === touch) {
                    desktop.clearInputs()
                    desktop.gestures = null
                }
            }
        }
        var bounds by remember(viewport) { mutableStateOf(viewport.bounds()) }
        val adapter = remember(touch) { AndroidTouchAdapter(touch) { bounds = viewport.bounds() } }
        AndroidView(modifier = Modifier.fillMaxSize(), factory = { ctx ->
            TouchSurfaceLayout(ctx).apply {
                // Coordinates from the remote framebuffer are always measured from the left edge.
                layoutDirection = View.LAYOUT_DIRECTION_LTR
                addView(SurfaceView(ctx).apply {
                    holder.addCallback(object : SurfaceHolder.Callback {
                        private var output: AndroidOutputSurface? = null
                        override fun surfaceCreated(holder: SurfaceHolder) {
                            output = AndroidOutputSurface(holder.surface).also(desktop.video::surfaceCreated)
                            desktop.surfaceReady()
                        }
                        override fun surfaceDestroyed(holder: SurfaceHolder) {
                            desktop.surfaceLost()
                            output?.let(desktop.video::surfaceDestroyed)
                            output = null
                        }
                        override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit
                    })
                })
            }
        }, update = { host ->
            host.setOnTouchListener(adapter)
            val child = host.getChildAt(0)
            val layout = child.layoutParams as FrameLayout.LayoutParams
            if (layout.width != bounds.width || layout.height != bounds.height ||
                layout.leftMargin != bounds.left || layout.topMargin != bounds.top) {
                child.layoutParams = FrameLayout.LayoutParams(bounds.width, bounds.height, Gravity.TOP or Gravity.START)
                    .apply { leftMargin = bounds.left; topMargin = bounds.top }
            }
        })
        CursorOverlay(desktop.cursor, state.mode, bounds, state.width, state.height)
    }
}

private fun ViewportTransform.bounds() = IntRect(
    IntOffset(left.roundToInt(), top.roundToInt()),
    IntSize(width.roundToInt().coerceAtLeast(1), height.roundToInt().coerceAtLeast(1)),
)

private class TouchSurfaceLayout(context: Context) : FrameLayout(context) {
    override fun performClick(): Boolean = super.performClick()
}
