package com.localdesk.android.video

import uniffi.localdesk_ffi.*

fun interface OutputSurface { fun valid(): Boolean }

interface HardwareDecoderAdapter {
    fun configure(config: FfiVideoConfig, surface: OutputSurface)
    fun dequeueInputBuffer(timeoutUs: Long): Int
    fun queueInputBuffer(index: Int, data: ByteArray, ptsUs: Long, flags: Int)
    fun dequeueOutputBuffer(timeoutUs: Long): Int
    fun releaseOutputBuffer(index: Int, render: Boolean)
    fun stopAndRelease()
}

fun codecSpecificData(config: FfiVideoConfig): List<ByteArray> {
    require(config.encapsulation == FfiEncapsulation.ANNEX_B)
    fun nal(bytes: ByteArray?) = byteArrayOf(0, 0, 0, 1) + requireNotNull(bytes).also { require(it.isNotEmpty()) }
    return with(config.parameterSets) {
        when (config.codec) {
            FfiCodec.H264 -> listOf(nal(sps), nal(pps))
            FfiCodec.HEVC -> listOf(nal(vps) + nal(sps) + nal(pps))
        }
    }
}

class VideoDecoderEngine(
    private val factory: () -> HardwareDecoderAdapter,
    private val clockMs: () -> Long = { System.nanoTime() / 1_000_000 },
    private val onFailure: () -> Unit = {},
    private val requestKeyframe: () -> Unit,
) {
    private sealed interface State {
        val surface: OutputSurface? get() = null
        val config: FfiVideoConfig? get() = null
    }
    private object Idle : State
    private class WaitingForSurface(override val config: FfiVideoConfig) : State
    private class WaitingForConfig(override val surface: OutputSurface) : State
    private sealed class Active(
        override val surface: OutputSurface,
        override val config: FfiVideoConfig,
        val codec: HardwareDecoderAdapter,
    ) : State
    private class AwaitingKeyframe(s: OutputSurface, c: FfiVideoConfig, d: HardwareDecoderAdapter) : Active(s, c, d)
    private class Running(s: OutputSurface, c: FfiVideoConfig, d: HardwareDecoderAdapter) : Active(s, c, d)
    private val lock = Any()
    private var state: State = Idle
    private var lastRequest: Long? = null
    private var starvation = 0
    private var closed = false
    @Volatile var droppedStaleGeneration = 0L
        private set
    @Volatile var droppedAwaitingKeyframe = 0L
        private set
    @Volatile var decoderResets = 0L
        private set

    private enum class Action { NONE, REQUEST, FAILED }

    private inline fun change(block: () -> Action) {
        when (synchronized(lock) { if (closed) return else block() }) {
            Action.REQUEST -> requestKeyframe()
            Action.FAILED -> onFailure()
            Action.NONE -> Unit
        }
    }

    private fun release() {
        (state as? Active)?.codec?.stopAndRelease()
        starvation = 0
    }

    private fun requestIfDue(now: Long, force: Boolean = false): Action {
        if (!force && lastRequest?.let { now - it < 250 } == true) return Action.NONE
        lastRequest = now
        return Action.REQUEST
    }

    private fun rebuild(
        surface: OutputSurface?,
        config: FfiVideoConfig?,
        now: Long,
        idrFollows: Boolean = false,
    ): Action {
        release()
        if (config == null) {
            state = surface?.let(::WaitingForConfig) ?: Idle
            return Action.NONE
        }
        state = WaitingForSurface(config)
        if (surface == null || !surface.valid()) return Action.NONE
        val codec = factory()
        try {
            codec.configure(config, surface)
        } catch (_: Exception) {
            codec.stopAndRelease()
            state = WaitingForConfig(surface)
            decoderResets++
            return Action.FAILED
        }
        state = AwaitingKeyframe(surface, config, codec)
        // FFI delivers the matching IDR immediately after a live config callback.
        lastRequest = null
        return if (idrFollows) Action.NONE else requestIfDue(now)
    }

    fun onVideoConfig(config: FfiVideoConfig) {
        val now = clockMs()
        change { rebuild(state.surface, config, now, idrFollows = true) }
    }

    fun surfaceCreated(surface: OutputSurface) {
        val now = clockMs()
        change { rebuild(surface, state.config, now) }
    }

    fun surfaceDestroyed(surface: OutputSurface) = change {
        if (state.surface === surface) {
            release()
            state = state.config?.let(::WaitingForSurface) ?: Idle
        }
        Action.NONE
    }

    fun onStreamReset() = change { rebuild(state.surface, null, 0) }

    fun close() = synchronized(lock) {
        closed = true
        release()
        state = Idle
    }

    fun onFrame(frame: FfiEncodedFrame) {
        val now = clockMs()
        change {
            if (state.config?.generation != frame.generation) {
                droppedStaleGeneration++
                return@change Action.NONE
            }
            val current = state as? Active ?: return@change Action.NONE
            if (!current.surface.valid()) return@change rebuild(null, current.config, now)
            if (current is AwaitingKeyframe && !frame.isKeyframe) {
                droppedAwaitingKeyframe++
                return@change requestIfDue(now)
            }
            val codec = current.codec
            try {
                drain(codec)
                val slot = codec.dequeueInputBuffer(10_000L)
                if (slot < 0) {
                    if (++starvation < 3) {
                        // With infinite GOP, losing even one reference requires a fresh IDR.
                        state = AwaitingKeyframe(current.surface, current.config, codec)
                        return@change requestIfDue(now, force = current is Running)
                    }
                } else {
                    starvation = 0
                    codec.queueInputBuffer(slot, frame.payload, frame.captureUs.toLong(), if (frame.isKeyframe) 1 else 0)
                    if (current is AwaitingKeyframe) state = Running(current.surface, current.config, codec)
                    drain(codec)
                    return@change Action.NONE
                }
            } catch (_: IllegalStateException) {
                // CodecException is also an IllegalStateException.
            }
            decoderResets++
            rebuild(current.surface, current.config, now)
        }
    }

    private fun drain(codec: HardwareDecoderAdapter) {
        var latest = -1
        while (true) {
            val next = codec.dequeueOutputBuffer(0)
            if (next == -1) break
            if (next < 0) continue // format or buffer change
            if (latest >= 0) codec.releaseOutputBuffer(latest, false)
            latest = next
        }
        if (latest >= 0) codec.releaseOutputBuffer(latest, true)
    }
}
