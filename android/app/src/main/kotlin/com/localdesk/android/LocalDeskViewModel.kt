package com.localdesk.android

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.localdesk.android.input.*
import com.localdesk.android.session.*
import com.localdesk.android.storage.EncryptedKnownHostStore
import com.localdesk.android.video.*
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.*
import uniffi.localdesk_ffi.*

data class SavedHost(val address: String, val fingerprint: String, val alias: String?)
data class Lobby(
    val hosts: List<SavedHost> = emptyList(),
    val busy: Boolean = true,
    val error: FfiDisconnectKind? = null,
)
data class Viewer(
    val status: String = "正在连接…",
    val width: Int = 1920,
    val height: Int = 1080,
    val cursor: FfiCursorSnapshot? = null,
    val monitors: List<FfiMonitorInfo> = emptyList(),
    val monitor: UInt = 0u,
    val locked: Boolean = false,
    val blocked: String? = null,
    val stats: FfiSessionStats? = null,
    val mode: TouchMode = TouchMode.TRACKPAD,
    val tools: Boolean = true,
    val sticky: Set<String> = emptySet(),
    val sync: Boolean = false,
    val paste: Boolean = false,
)

typealias Connector = (FfiConnectConfig, FfiKnownHostStore, FfiSessionConsumer) -> FfiSessionClient

class LocalDeskViewModel(
    private val store: EncryptedKnownHostStore,
    private val io: CoroutineDispatcher = Dispatchers.IO,
    private val connectNative: Connector = FfiSessionClient.Companion::connect,
) : ViewModel() {
    private val lobbyState = MutableStateFlow(Lobby())
    val lobby = lobbyState.asStateFlow()
    private val active = MutableStateFlow<Desktop?>(null)
    val desktop = active.asStateFlow()

    init { refresh() }

    private fun refresh(error: FfiDisconnectKind? = null, operation: () -> Unit = {}) {
        lobbyState.value = Lobby()
        viewModelScope.launch {
            lobbyState.value = try {
                val hosts = withContext(io) {
                    operation()
                    store.load().map { SavedHost(it.address, it.fingerprint, it.alias) }
                }
                Lobby(hosts, false, error)
            } catch (_: FfiException.KnownHostStore) {
                Lobby(busy = false, error = FfiDisconnectKind.KNOWN_HOST_STORE)
            }
        }
    }

    fun forget(address: String) = refresh { store.forgetHost(address) }
    fun reset() = refresh { store.resetCorruptedStore() }

    fun connect(config: FfiConnectConfig) {
        if (lobby.value.busy || active.value != null || lobby.value.error == FfiDisconnectKind.KNOWN_HOST_STORE) return
        val screen = Desktop(viewModelScope, ::end)
        try {
            screen.open(config, store, connectNative, io)
            active.value = screen
        } catch (error: FfiException) {
            screen.video.close()
            val reason = when (error) {
                is FfiException.KnownHostStore -> FfiDisconnectKind.KNOWN_HOST_STORE
                else -> FfiDisconnectKind.PROTOCOL_ERROR
            }
            refresh(reason)
        }
    }

    private fun end(screen: Desktop, reason: FfiDisconnectKind) {
        if (active.value !== screen) return
        active.value = null
        lobbyState.value = Lobby()
        val shutdown = screen.close(reason)
        viewModelScope.launch {
            shutdown.join()
            refresh(reason.takeUnless { it == FfiDisconnectKind.LOCAL_CLOSE })
        }
    }

    fun disconnect() { active.value?.let { end(it, FfiDisconnectKind.LOCAL_CLOSE) } }
    fun stop(rotating: Boolean) { active.value?.stop(rotating) }
    fun start() { active.value?.start() }
    override fun onCleared() {
        active.value?.close(FfiDisconnectKind.LOCAL_CLOSE)
        active.value = null
    }
}

/** Native callbacks deliver video on the worker and serialize UI/input on Main. */
class Desktop(
    private val scope: CoroutineScope,
    private val ended: (Desktop, FfiDisconnectKind) -> Unit,
) : FfiSessionConsumer, InputDispatcher {
    private val screen = MutableStateFlow(Viewer())
    val state = screen.asStateFlow()
    private lateinit var client: RustClient
    private lateinit var session: SessionController
    private var polling: Job? = null
    private var closed = false
    private var paused = false
    private val keyboard = KeyboardInputMapper(this)
    var gestures: TouchGestureController? = null
    val clipboardUpdates = MutableSharedFlow<Clip>(extraBufferCapacity = 1, onBufferOverflow = kotlinx.coroutines.channels.BufferOverflow.DROP_OLDEST)

    private fun post(block: () -> Unit) {
        scope.launch(Dispatchers.Main) { if (!closed) block() }
    }

    val video = VideoDecoderEngine(::AndroidMediaCodecAdapter,
        onFailure = { post { ended(this, FfiDisconnectKind.PROTOCOL_ERROR) } },
        requestKeyframe = { post { refreshFrame() } })

    fun open(config: FfiConnectConfig, store: FfiKnownHostStore, connector: Connector, io: CoroutineDispatcher) {
        client = RustClient(connector(config, store, this))
        session = SessionController(client, ::clearInputs, video::close, io)
        polling = scope.launch {
            while (isActive) {
                delay(1000)
                if (!paused && !closed) {
                    val phase = client.ffi.phase()
                    if (phase is FfiSessionPhase.Connected) {
                        val stats = client.ffi.snapshotStats()
                        screen.update { it.copy(stats = stats, locked = phase.hostLocked, blocked = phase.inputBlockReason) }
                    }
                }
            }
        }
    }

    override fun onStreamReset(reset: FfiStreamReset) = video.onStreamReset()
    override fun onVideoConfig(config: FfiVideoConfig) {
        video.onVideoConfig(config)
        screen.update { it.copy(width = config.width.toInt(), height = config.height.toInt()) }
    }
    override fun onFrame(frame: FfiEncodedFrame) = video.onFrame(frame)

    override fun onEvent(event: FfiSessionEvent) = post {
        when (event) {
            is FfiSessionEvent.Connected -> screen.update { it.copy(status = "已连接", blocked = null) }
            is FfiSessionEvent.Reconnecting -> {
                clearInputs()
                screen.update { it.copy(status = "重连中 · ${event.attempt}", stats = null) }
            }
            is FfiSessionEvent.Ended -> ended(this, event.kind)
            is FfiSessionEvent.HostStatus -> screen.update { it.copy(locked = event.locked) }
            is FfiSessionEvent.Monitors -> screen.update { it.copy(monitors = event.monitors, monitor = event.activeIndex) }
            is FfiSessionEvent.CursorUpdated -> {
                val cursor = event.cursor
                val x = cursor.x
                val y = cursor.y
                if (x != null && y != null) gestures?.cursor = Point(x, y)
                screen.update { it.copy(cursor = cursor) }
            }
            is FfiSessionEvent.ClipboardText -> if (state.value.sync && !paused) clipboardUpdates.tryEmit(Clip.Text(event.text))
            is FfiSessionEvent.ClipboardPng -> if (state.value.sync && !paused) clipboardUpdates.tryEmit(Clip.Png(event.png))
            is FfiSessionEvent.Pong -> Unit
        }
    }

    fun stop(rotating: Boolean) {
        if (!rotating) paused = true
        session.onStop(rotating)
    }

    fun start() {
        session.onStart()
        paused = false
    }

    fun close(reason: FfiDisconnectKind): Job {
        polling?.cancel()
        val job = session.onEnded(reason)
        closed = true
        return job
    }

    fun clearInputs() {
        gestures?.cancelAndRelease()
        keyboard.onBackground()
        screen.update { it.copy(sticky = emptySet(), paste = false) }
    }

    fun tools() = screen.update { it.copy(tools = !it.tools) }
    fun changeMode() {
        val mode = if (state.value.mode == TouchMode.TRACKPAD) TouchMode.DIRECT_TOUCH else TouchMode.TRACKPAD
        gestures?.mode = mode
        screen.update { it.copy(mode = mode) }
    }
    fun sync() = screen.update { it.copy(sync = !it.sync) }
    fun sendClip(clip: Clip) {
        if (closed || paused || !state.value.sync) return
        when (clip) {
            is Clip.Text -> clipboard(clip.value)
            is Clip.Png -> client.ffi.sendClipboardPng(clip.bytes)
        }
    }
    fun monitor(index: UInt) { if (!closed) client.ffi.switchMonitor(index) }
    fun refreshFrame() { if (!closed) client.ffi.requestKeyframe() }

    fun hardware(code: Int, down: Boolean): Boolean {
        if (closed || paused) return false
        val handled = keyboard.hardware(code, down)
        screen.update { it.copy(sticky = keyboard.sticky) }
        return handled
    }

    fun shortcut(code: String, vararg modifiers: String) {
        if (code in KeyboardInputMapper.modifiers) keyboard.toggle(code)
        else keyboard.tap(code, *modifiers)
        screen.update { it.copy(sticky = keyboard.sticky, paste = false) }
    }

    fun commit(text: String) {
        val paste = keyboard.commit(text)
        screen.update { it.copy(sticky = keyboard.sticky, paste = paste) }
    }

    override fun move(point: Point) { if (!closed) client.move(point) }
    override fun wheel(dx: Int, dy: Int) { if (!closed) client.wheel(dx, dy) }
    override fun button(button: FfiMouseButton, down: Boolean, point: Point) {
        if (!closed) client.button(button, down, point)
    }
    override fun key(hid: UInt, down: Boolean) { if (!closed) client.key(hid, down) }
    override fun clipboard(text: String) { if (!closed) client.clipboard(text) }
    override fun releaseAllInputs() { if (!closed) client.releaseAllInputs() }
}
