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
data class ConnectDraft(
    val address: String = "",
    val alias: String = "",
    val pin: String = "",
    val tofu: Boolean = false,
    val advanced: Boolean = false,
)
data class CursorUiState(val point: Point = Point(.5f, .5f), val remote: FfiCursorSnapshot? = null)
data class Lobby(
    val hosts: List<SavedHost> = emptyList(),
    val busy: Boolean = true,
    val error: FfiDisconnectKind? = null,
)
data class Viewer(
    val status: String = "正在连接…",
    val width: Int = 1920,
    val height: Int = 1080,
    val reconnecting: Boolean = false,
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
    val bitrateKbps: Double? = null,
    val videoMetrics: VideoMetrics? = null,
    val sensitivity: TrackpadSensitivity = TrackpadSensitivity.MEDIUM,
)

typealias Connector = (FfiConnectConfig, FfiKnownHostStore, FfiSessionConsumer) -> FfiSessionClient

class LocalDeskViewModel(
    private val store: EncryptedKnownHostStore,
    private val io: CoroutineDispatcher = Dispatchers.IO,
    private val parsePairingUri: (String) -> FfiPairingInfo = ::parsePairingUri,
    private val connectNative: Connector = FfiSessionClient.Companion::connect,
) : ViewModel() {
    private val lobbyState = MutableStateFlow(Lobby())
    private val draftState = MutableStateFlow(ConnectDraft())
    val connectDraft = draftState.asStateFlow()
    val lobby = lobbyState.asStateFlow()
    private val active = MutableStateFlow<Desktop?>(null)
    val desktop = active.asStateFlow()

    private val pending = MutableStateFlow<String?>(null)
    val pendingSecret = pending.asStateFlow()
    private val notice = MutableStateFlow<String?>(null)
    val importNotice = notice.asStateFlow()
    private val failure = MutableStateFlow<String?>(null)
    val importError = failure.asStateFlow()
    // An import without a token must also clear any previous form credential.
    private val revision = MutableStateFlow(0L)
    val importRevision = revision.asStateFlow()

    fun consumePendingSecret(): String? = pending.getAndUpdate { null }

    fun clearImportFeedback() {
        notice.value = null
        failure.value = null
    }

    fun importPairingUri(raw: String): Boolean {
        clearImportFeedback()
        if (active.value != null) {
            failure.value = "请先结束当前会话再导入配对链接"
            return false
        }
        val info = try {
            parsePairingUri(raw)
        } catch (_: Exception) {
            failure.value = "配对链接无效，请重新扫码或复制完整链接"
            return false
        }
        draftState.value = ConnectDraft(info.address, info.alias.orEmpty(), info.fingerprint,
            tofu = false, advanced = true)
        pending.value = info.token
        notice.value = if (info.token != null) "已从配对链接填入，请核对指纹后点击连接桌面"
            else "已填入主机地址与指纹，请补充配对口令后连接"
        revision.value++
        return true
    }

    private var sensitivity = TrackpadSensitivity.MEDIUM

    private var refreshJob: Job? = null

    init { refresh() }

    private fun refresh(error: FfiDisconnectKind? = null, operation: () -> Unit = {}) {
        refreshJob?.cancel()
        lobbyState.value = Lobby()
        refreshJob = viewModelScope.launch {
            val result = try {
                val hosts = withContext(io) {
                    operation()
                    store.load().map { SavedHost(it.address, it.fingerprint, it.alias) }
                }
                Lobby(hosts, false, error)
            } catch (_: FfiException.KnownHostStore) {
                Lobby(busy = false, error = FfiDisconnectKind.KNOWN_HOST_STORE)
            }
            ensureActive()
            lobbyState.value = result
        }
    }

    fun updateDraft(draft: ConnectDraft) { draftState.value = draft }
    fun forget(address: String) = refresh { store.forgetHost(address) }
    fun reset() = refresh { store.resetCorruptedStore() }

    fun connect(config: FfiConnectConfig) {
        if (lobby.value.busy || active.value != null || lobby.value.error == FfiDisconnectKind.KNOWN_HOST_STORE) return
        if (connectDraft.value.address.isBlank()) {
            updateDraft(ConnectDraft(config.address, config.alias.orEmpty(), config.fingerprint.orEmpty(), config.tofu))
        }
        consumePendingSecret()
        clearImportFeedback()
        val screen = Desktop(viewModelScope, ::end, sensitivity, { sensitivity = it })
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
        consumePendingSecret()
        active.value?.close(FfiDisconnectKind.LOCAL_CLOSE)
        active.value = null
    }
}

/** Native callbacks deliver video on the worker and serialize UI/input on Main. */
class Desktop(
    private val scope: CoroutineScope,
    private val ended: (Desktop, FfiDisconnectKind) -> Unit,
    sensitivity: TrackpadSensitivity = TrackpadSensitivity.MEDIUM,
    private val rememberSensitivity: (TrackpadSensitivity) -> Unit = {},
    private val nowMs: () -> Long = { System.nanoTime() / 1_000_000 },
) : FfiSessionConsumer, InputDispatcher {
    private val screen = MutableStateFlow(Viewer(sensitivity = sensitivity))
    private val cursorState = MutableStateFlow(CursorUiState())
    val cursor = cursorState.asStateFlow()
    private var sample: Pair<Long, ULong>? = null
    private var pendingMotion: Job? = null
    val state = screen.asStateFlow()
    @Volatile private lateinit var client: RustClient
    private lateinit var session: SessionController
    private var polling: Job? = null
    @Volatile private var closed = false
    private var paused = false
    private val keyboard = KeyboardInputMapper(this)
    private val cursorReconciler = CursorReconciler { point -> gestures?.cursor = point }
    private lateinit var motion: MotionCoalescer
    var gestures: TouchGestureController? = null
    val clipboardUpdates = MutableSharedFlow<Clip>(extraBufferCapacity = 1, onBufferOverflow = kotlinx.coroutines.channels.BufferOverflow.DROP_OLDEST)

    private fun post(block: () -> Unit) {
        scope.launch(Dispatchers.Main) { if (!closed) block() }
    }

    val video = VideoDecoderEngine(::AndroidMediaCodecAdapter,
        onFailure = { post { ended(this, FfiDisconnectKind.PROTOCOL_ERROR) } },
        requestRecovery = { seq ->
            if (!closed && ::client.isInitialized) client.ffi.requestRecovery(seq)
        })

    fun open(config: FfiConnectConfig, store: FfiKnownHostStore, connector: Connector, io: CoroutineDispatcher) {
        client = RustClient(connector(config, store, this))
        motion = MotionCoalescer { point -> if (!closed) client.move(point) }
        session = SessionController(client, ::clearInputs, video::close, io, video::reportIfAwaiting)
        polling = scope.launch {
            while (isActive) {
                delay(1000)
                if (!paused && !closed) {
                    val phase = client.ffi.phase()
                    if (phase is FfiSessionPhase.Connected) {
                        val stats = client.ffi.snapshotStats()
                        val now = nowMs()
                        val rate = sample?.let { (time, bytes) ->
                            if (now > time && stats.videoBytes >= bytes) {
                                (stats.videoBytes - bytes).toDouble() * 8 / (now - time)
                            } else null
                        }
                        sample = now to stats.videoBytes
                        val metrics = video.snapshotMetrics()
                        screen.update {
                            it.copy(stats = stats, bitrateKbps = rate, videoMetrics = metrics,
                                locked = phase.hostLocked, blocked = phase.inputBlockReason)
                        }
                    }
                }
            }
        }
    }

    override fun onStreamReset(reset: FfiStreamReset) = video.onStreamReset()
    override fun onVideoConfig(config: FfiVideoConfig) {
        video.onVideoConfig(config)
        screen.update { it.copy(width = config.width.toInt().coerceAtLeast(1), height = config.height.toInt().coerceAtLeast(1)) }
    }
    override fun onFrame(frame: FfiEncodedFrame) = video.onFrame(frame)

    override fun onEvent(event: FfiSessionEvent) = post {
        when (event) {
            is FfiSessionEvent.Connected -> {
                sample = null
                screen.update { it.copy(status = "已连接", reconnecting = false, blocked = null) }
                video.reportIfAwaiting()
            }
            is FfiSessionEvent.Reconnecting -> {
                clearInputs()
                sample = null
                screen.update {
                    it.copy(status = "重连中… 第 ${event.attempt} 次", reconnecting = true,
                        stats = null, bitrateKbps = null, blocked = null, locked = false)
                }
            }
            is FfiSessionEvent.Ended -> ended(this, event.kind)
            is FfiSessionEvent.HostStatus -> screen.update { it.copy(locked = event.locked) }
            is FfiSessionEvent.Monitors -> screen.update { it.copy(monitors = event.monitors, monitor = event.activeIndex) }
            is FfiSessionEvent.CursorUpdated -> {
                cursorReconciler.onRemoteCursor(event.cursor, nowMs())
                cursorState.update {
                    CursorUiState(cursorReconciler.localPos ?: it.point, cursorReconciler.remoteCursor)
                }
            }
            is FfiSessionEvent.ClipboardText -> if (state.value.sync && !paused) clipboardUpdates.tryEmit(Clip.Text(event.text))
            is FfiSessionEvent.ClipboardPng -> if (state.value.sync && !paused) clipboardUpdates.tryEmit(Clip.Png(event.png))
            is FfiSessionEvent.Pong -> Unit
        }
    }

    fun stop(rotating: Boolean) {
        if (!rotating) {
            paused = true
            sample = null
        }
        session.onStop(rotating)
    }

    fun start() {
        session.onStart()
        paused = false
    }

    fun surfaceReady() { session.onSurfaceReady() }
    fun surfaceLost() { session.onSurfaceLost() }

    fun close(reason: FfiDisconnectKind): Job {
        closed = true
        pendingMotion?.cancel()
        pendingMotion = null
        polling?.cancel()
        return session.onEnded(reason)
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
    fun reconnectNow(): Boolean = !closed && session.reconnectNow()
    fun setSensitivity(value: TrackpadSensitivity) {
        gestures?.sensitivity = value
        rememberSensitivity(value)
        screen.update { it.copy(sensitivity = value) }
    }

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

    fun onGesture(active: Boolean) {
        cursorReconciler.onLocalGestureActive(active, nowMs())
        if (!active) flushMotion()
    }

    private fun flushMotion() {
        pendingMotion?.cancel()
        pendingMotion = null
        motion.barrier(nowMs())
    }

    override fun move(point: Point) {
        if (closed || paused) return
        val now = nowMs()
        cursorReconciler.onLocalMove(point, now)
        cursorState.update { it.copy(point = point) }
        val wait = motion.offer(point, now)
        if (wait == 0L) {
            pendingMotion?.cancel()
            pendingMotion = null
        } else if (pendingMotion == null) {
            pendingMotion = scope.launch {
                delay(wait)
                pendingMotion = null
                motion.flush(nowMs())
            }
        }
    }

    override fun wheel(dx: Int, dy: Int) {
        if (closed) return
        flushMotion()
        client.wheel(dx, dy)
    }

    override fun button(button: FfiMouseButton, down: Boolean, point: Point) {
        if (closed) return
        flushMotion()
        client.button(button, down, point)
    }

    override fun key(hid: UInt, down: Boolean) { if (!closed) client.key(hid, down) }
    override fun clipboard(text: String) { if (!closed) client.clipboard(text) }
    override fun releaseAllInputs() {
        if (closed) return
        flushMotion()
        client.releaseAllInputs()
    }
}
