package com.localdesk.android.video

import java.util.concurrent.atomic.AtomicBoolean
import kotlin.concurrent.thread
import android.media.MediaCodec
import uniffi.localdesk_ffi.*

fun interface OutputSurface { fun valid(): Boolean }

data class DequeuedOutput(val index: Int, val ptsUs: Long)
data class VideoMetrics(
    val renderedFrames: Long = 0,
    val renderedFps: Float = 0f,
    val lastDecodeLatencyUs: Long = 0,
    val droppedLateOutputs: Long = 0,
    val droppedStaleGeneration: Long = 0,
    val droppedAwaitingKeyframe: Long = 0,
    val decoderResets: Long = 0,
)
interface HardwareDecoderAdapter {
    fun configure(config: FfiVideoConfig, surface: OutputSurface)
    fun dequeueInputBuffer(timeoutUs: Long): Int
    fun queueInputBuffer(index: Int, data: ByteArray, ptsUs: Long, flags: Int)
    fun dequeueOutputBuffer(timeoutUs: Long): DequeuedOutput?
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

fun interface OutputDrainHandle { fun stopAndJoin() }
fun interface OutputDrainScheduler { fun start(run: () -> Unit): OutputDrainHandle }

private val outputThread = OutputDrainScheduler { run ->
    val worker = thread(isDaemon = true, name = "localdesk-media-out", priority = Thread.MAX_PRIORITY, block = run)
    OutputDrainHandle {
        var interrupted = false
        while (worker.isAlive) {
            try {
                worker.join()
            } catch (_: InterruptedException) {
                interrupted = true
            }
        }
        if (interrupted) Thread.currentThread().interrupt()
    }
}

class VideoDecoderEngine(
    private val factory: () -> HardwareDecoderAdapter,
    private val clockNs: () -> Long = System::nanoTime,
    private val scheduler: OutputDrainScheduler = outputThread,
    private val onFailure: () -> Unit = {},
    private val requestRecovery: (ULong?) -> Unit,
) {
    private enum class Phase { AwaitingKeyframe, Running }
    private enum class Action { NONE, REQUEST, FAILED }

    private class Active(val codec: HardwareDecoderAdapter) {
        val active = AtomicBoolean(true)
        lateinit var drain: OutputDrainHandle
        var phase = Phase.AwaitingKeyframe
        var starvation = 0
        val submissions = linkedMapOf<Long, Long>()
    }

    // Serialize all input and Surface changes. Only publication and detachment
    // need lock. The output thread uses its own submission and metrics locks.
    private val recovery = java.util.concurrent.Executors.newSingleThreadExecutor { task ->
        Thread(task, "localdesk-media-recovery").apply { isDaemon = true }
    }
    private val codecLifecycleLock = Any()
    private val lock = Any()
    private var state: Active? = null
    private var surface: OutputSurface? = null
    private var config: FfiVideoConfig? = null
    private var closed = false
    private var firstNs: Long? = null
    private var lastPts = -1L
    private var recoveringOutput = false
    private val renders = ArrayDeque<Long>()
    private var rendered = 0L
    private var late = 0L
    private var latencyUs = 0L
    @Volatile var droppedStaleGeneration = 0L
        private set
    @Volatile var droppedAwaitingKeyframe = 0L
        private set
    @Volatile var decoderResets = 0L
        private set

    private fun trim(now: Long) {
        while (renders.isNotEmpty() && now - renders.first() >= 1_000_000_000L) renders.removeFirst()
    }

    fun snapshotMetrics() = synchronized(renders) {
        trim(clockNs())
        VideoMetrics(rendered, renders.size.toFloat(), latencyUs, late,
            droppedStaleGeneration, droppedAwaitingKeyframe, decoderResets)
    }

    private fun drain(owner: Active) {
        val codec = owner.codec
        val active = owner.active
        try {
            while (active.get()) {
                var latest = codec.dequeueOutputBuffer(10_000L) ?: continue
                while (owner.active.get()) {
                    val next = codec.dequeueOutputBuffer(0L) ?: break
                    codec.releaseOutputBuffer(latest.index, false)
                    synchronized(owner.submissions) { owner.submissions.remove(latest.ptsUs) }
                    synchronized(renders) { late++ }
                    latest = next
                }
                if (!active.get()) return
                codec.releaseOutputBuffer(latest.index, true)
                val now = clockNs()
                val submitted = synchronized(owner.submissions) { owner.submissions.remove(latest.ptsUs) }
                synchronized(renders) {
                    if (submitted != null) latencyUs = (now - submitted).coerceAtLeast(0L) / 1000
                    rendered++
                    renders.addLast(now)
                    trim(now)
                }
            }
        } catch (_: IllegalStateException) {
            if (active.compareAndSet(true, false)) {
                recovery.execute {
                    change {
                        if (state !== owner) return@change Action.NONE
                        decoderResets++
                        // A replacement that fails before accepting input must
                        // not spawn an unbounded chain of new decoder threads.
                        if (recoveringOutput) {
                            release()
                            Action.FAILED
                        } else {
                            recoveringOutput = true
                            rebuild()
                        }
                    }
                }
            }
        }
    }

    private inline fun change(afterSeq: ULong? = null, block: () -> Action) {
        synchronized(codecLifecycleLock) {
            if (closed) return
            when (block()) {
                Action.REQUEST -> requestRecovery(afterSeq)
                Action.FAILED -> onFailure()
                Action.NONE -> Unit
            }
        }
    }

    private fun release() {
        val old = synchronized(lock) {
            val prior = state ?: return
            prior.active.set(false)
            state = null
            prior
        }
        old.drain.stopAndJoin()
        old.codec.stopAndRelease()
    }

    private fun rebuild(idrFollows: Boolean = false): Action {
        release()
        val output = surface?.takeIf { it.valid() } ?: return Action.NONE
        val format = config ?: return Action.NONE
        val next = Active(factory())
        try {
            next.codec.configure(format, output)
            next.drain = scheduler.start { drain(next) }
        } catch (_: Exception) {
            next.codec.stopAndRelease()
            decoderResets++
            return Action.FAILED
        }
        synchronized(lock) { state = next }
        return if (idrFollows) Action.NONE else Action.REQUEST
    }

    fun onVideoConfig(config: FfiVideoConfig) = change {
        this.config = config
        recoveringOutput = false
        rebuild(idrFollows = true)
    }

    fun surfaceCreated(surface: OutputSurface) = change {
        this.surface = surface
        rebuild()
    }

    fun surfaceDestroyed(surface: OutputSurface) = change {
        if (this.surface === surface) {
            this.surface = null
            release()
        }
        Action.NONE
    }

    fun onStreamReset() = change {
        config = null
        release()
        Action.NONE
    }

    fun close() {
        synchronized(codecLifecycleLock) {
            closed = true
            surface = null
            config = null
            release()
            recovery.shutdown()
        }
        var interrupted = false
        while (!recovery.isTerminated) {
            try {
                recovery.awaitTermination(1, java.util.concurrent.TimeUnit.SECONDS)
            } catch (_: InterruptedException) {
                interrupted = true
            }
        }
        if (interrupted) Thread.currentThread().interrupt()
    }

    fun reportIfAwaiting() = change {
        if (state?.phase == Phase.AwaitingKeyframe) Action.REQUEST else Action.NONE
    }

    fun onFrame(frame: FfiEncodedFrame) = change(frame.seq) {
        if (config?.generation != frame.generation) {
            droppedStaleGeneration++
            return@change Action.NONE
        }
        val current = state ?: return@change Action.NONE
        if (!current.active.get()) return@change Action.NONE
        if (surface?.valid() != true) {
            release()
            return@change Action.NONE
        }
        if (current.phase == Phase.AwaitingKeyframe && !frame.isKeyframe) {
            droppedAwaitingKeyframe++
            return@change Action.REQUEST
        }
        try {
            val slot = current.codec.dequeueInputBuffer(10_000L)
            if (slot >= 0) {
                val now = clockNs()
                val origin = firstNs ?: now.also { firstNs = it }
                val pts = maxOf(lastPts + 1, (now - origin) / 1000)
                lastPts = pts
                synchronized(current.submissions) {
                    // Some drivers discard pictures without returning a buffer.
                    if (current.submissions.size >= 256) current.submissions.remove(current.submissions.keys.first())
                    current.submissions[pts] = now
                }
                current.codec.queueInputBuffer(slot, frame.payload, pts,
                    if (frame.isKeyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
                current.starvation = 0
                current.phase = Phase.Running
                recoveringOutput = false
                return@change Action.NONE
            }
            if (++current.starvation < 3) {
                current.phase = Phase.AwaitingKeyframe
                return@change Action.REQUEST
            }
        } catch (_: IllegalStateException) {
            // Recover a failed input port through the same serialized lifecycle.
        }
        decoderResets++
        rebuild()
    }
}
