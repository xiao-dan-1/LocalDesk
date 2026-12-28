package com.localdesk.android.session

import com.localdesk.android.input.*
import kotlinx.coroutines.*
import uniffi.localdesk_ffi.*

interface NativeSessionClient {
    fun enterBackground(): Boolean
    fun enterForeground(): Boolean
    fun reconnectNow(): Boolean
    fun closeSession()
    fun waitStopped(timeoutMs: ULong): Boolean
    fun destroy()
}

class RustClient(val ffi: FfiSessionClient) : NativeSessionClient, InputDispatcher {
    override fun enterBackground() = ffi.enterBackground()
    override fun enterForeground() = ffi.enterForeground()
    override fun reconnectNow() = ffi.reconnectNow()
    override fun closeSession() = ffi.closeSession()
    override fun waitStopped(timeoutMs: ULong) = ffi.waitStopped(timeoutMs)
    override fun destroy() = ffi.destroy()
    override fun move(point: Point) { ffi.sendMouseMove(point.x, point.y) }
    override fun button(button: FfiMouseButton, down: Boolean, point: Point) {
        ffi.sendMouseButton(button, down, point.x, point.y)
    }
    override fun wheel(dx: Int, dy: Int) { ffi.sendMouseWheel(dx, dy) }
    override fun key(hid: UInt, down: Boolean) { ffi.sendKey(hid, down) }
    override fun clipboard(text: String) { ffi.sendClipboardText(text) }
    override fun releaseAllInputs() { ffi.releaseAllInputs() }
}

/** Main-thread owner. Shutdown has its own lifetime so onCleared cannot cancel it. */
class SessionController(
    private val native: NativeSessionClient,
    private val clearInputs: () -> Unit,
    private val releaseVideo: () -> Unit,
    private val io: CoroutineDispatcher = Dispatchers.IO,
    private val ensureVideoFrame: () -> Unit = {},
) {
    private var background = false
    private var surfaceReady = false
    private var closing: Job? = null

    fun onStop(isChangingConfigurations: Boolean) {
        if (closing != null || background) return
        if (isChangingConfigurations) return
        clearInputs()
        native.enterBackground()
        background = true
    }

    fun onStart() {
        if (closing == null && background) {
            native.enterForeground()
            background = false
            if (surfaceReady) ensureVideoFrame()
        }
    }

    fun onSurfaceReady() {
        surfaceReady = true
        if (!background && closing == null) ensureVideoFrame()
    }
    fun onSurfaceLost() { surfaceReady = false }
    fun reconnectNow(): Boolean = closing == null && !background && native.reconnectNow()

    fun onEnded(kind: FfiDisconnectKind): Job {
        // All Ended events are terminal. Rust owns recoverable reconnects.
        terminalKind = kind
        return disconnect()
    }

    var terminalKind: FfiDisconnectKind? = null
        private set

    fun disconnect(): Job {
        closing?.let { return it }
        clearInputs()
        return CoroutineScope(io).launch {
            try {
                native.closeSession()
                native.waitStopped(2000uL)
            } finally {
                try {
                    releaseVideo()
                } finally {
                    native.destroy()
                }
            }
        }.also { closing = it }
    }
}
