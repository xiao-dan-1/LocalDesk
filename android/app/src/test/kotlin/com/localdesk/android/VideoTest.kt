package com.localdesk.android

import com.localdesk.android.video.*
import org.junit.*
import org.junit.Assert.*
import uniffi.localdesk_ffi.*

class RecordingCodec : HardwareDecoderAdapter {
    var stopped = false
    var fail = false
    var input = 0
    var csd = emptyList<ByteArray>()
    val calls = mutableListOf<String>()
    val flags = mutableListOf<Int>()
    val outputs = ArrayDeque<Int>()
    val rendered = mutableListOf<Pair<Int, Boolean>>()
    override fun configure(config: FfiVideoConfig, surface: OutputSurface) {
        check(surface.valid())
        csd = codecSpecificData(config)
    }
    override fun dequeueInputBuffer(timeoutUs: Long): Int {
        check(!fail && !stopped)
        calls += "input($timeoutUs)"
        return input
    }
    override fun queueInputBuffer(index: Int, data: ByteArray, ptsUs: Long, flags: Int) {
        check(!stopped && data.isNotEmpty())
        calls += "queue"
        this.flags += flags
    }
    override fun dequeueOutputBuffer(timeoutUs: Long): Int {
        calls += "output($timeoutUs)"
        check(timeoutUs == 0L)
        return outputs.removeFirstOrNull() ?: -1
    }
    override fun releaseOutputBuffer(index: Int, render: Boolean) {
        calls += "release($index)"
        rendered += index to render
    }
    override fun stopAndRelease() { check(!stopped); stopped = true }
}

class VideoTest {
    private val surface = OutputSurface { true }
    private val config = FfiVideoConfig(1u, FfiCodec.H264, FfiChroma.YUV420, 1920u, 1080u,
        false, FfiEncapsulation.ANNEX_B, "", byteArrayOf(), FfiParameterSets(null, byteArrayOf(7), byteArrayOf(8)))
    private val key = FfiEncodedFrame(1u, 0u, 1920u, 1080u, FfiCodec.H264, FfiChroma.YUV420, true, 1u, byteArrayOf(5))
    private var time = 0L
    private val codecs = mutableListOf<RecordingCodec>()
    private var requests = 0
    private val engine = VideoDecoderEngine({ RecordingCodec().also(codecs::add) }, { time }) { requests++ }

    @Before fun prepare() {
        engine.onVideoConfig(config)
        assertTrue(codecs.isEmpty())
        engine.surfaceCreated(surface)
        assertEquals(1, requests)
    }

    @Test fun drainBeforeBoundedInputWait() {
        val codec = codecs.single()
        codec.outputs.addLast(4)
        engine.onFrame(key)
        assertEquals(listOf("output(0)", "output(0)", "release(4)", "input(10000)", "queue", "output(0)"), codec.calls)
    }

    @Test fun runningDropBlocksDependentFramesUntilNextIdr() {
        val codec = codecs.single()
        val delta = key.copy(isKeyframe = false)
        engine.onFrame(key)
        codec.input = -1
        engine.onFrame(delta)
        assertEquals(2, requests) // Immediate even within the previous request window.
        codec.input = 0
        time = 249L
        engine.onFrame(delta)
        assertEquals(listOf(1), codec.flags)
        assertEquals(1L, engine.droppedAwaitingKeyframe)
        assertEquals(2, requests)
        time = 250L
        engine.onFrame(delta)
        assertEquals(3, requests)
        engine.onFrame(key)
        engine.onFrame(delta)
        assertEquals(listOf(1, 1, 0), codec.flags)
        assertEquals(0L, engine.decoderResets)
        assertFalse(codec.stopped)
    }

    @Test fun liveConfigExpectsInlineIdrButCachedConfigRequestsOne() {
        assertEquals(1, requests) // prepare attached the surface to a cached config.
        engine.onStreamReset()
        engine.onVideoConfig(config)
        assertEquals(1, requests)
        engine.onFrame(key)
        assertEquals(listOf(1), codecs.last().flags)
        assertEquals(1, requests)
    }

    @Test fun lostInlineIdrRequestsImmediatelyThenThrottlesUntilRebuild() {
        engine.onVideoConfig(config)
        assertEquals(1, requests)
        val codec = codecs.last()
        codec.input = -1
        engine.onFrame(key)
        assertEquals(2, requests)
        time = 249L
        engine.onFrame(key)
        assertEquals(2, requests)
        assertFalse(codec.stopped)
        engine.onFrame(key)
        assertTrue(codec.stopped)
        assertEquals(1L, engine.decoderResets)
        assertEquals(3, requests)
    }

    @Test fun deltaBeforeIdr() {
        val delta = key.copy(isKeyframe = false)
        listOf(0L, 249L, 250L).forEach { time = it; engine.onFrame(delta) }
        assertTrue(codecs.single().flags.isEmpty())
        assertEquals(2, requests)
        assertEquals(3L, engine.droppedAwaitingKeyframe)
        engine.onFrame(key)
        engine.onFrame(delta)
        assertEquals(listOf(1, 0), codecs.single().flags)
    }

    @Test fun destroySynchronouslyThenRecover() {
        engine.surfaceDestroyed(surface)
        assertTrue(codecs.single().stopped)
        engine.onFrame(key)
        engine.surfaceCreated(surface)
        assertEquals(2, requests)
        engine.onFrame(key)
        assertEquals(listOf(1), codecs.last().flags)
    }

    @Test fun lateDestroyCannotDetachNewSurface() {
        engine.surfaceCreated(OutputSurface { true })
        engine.surfaceDestroyed(surface)
        assertFalse(codecs.last().stopped)
        engine.close()
        engine.surfaceCreated(surface)
        assertTrue(codecs.all { it.stopped })
    }

    @Test fun changeGeneration() {
        engine.onFrame(key.copy(generation = 2u))
        assertEquals(1L, engine.droppedStaleGeneration)
        assertTrue(codecs.single().flags.isEmpty())
        engine.onStreamReset()
        assertTrue(codecs.single().stopped)
        engine.surfaceDestroyed(surface)
        engine.surfaceCreated(surface)
        assertEquals(1, codecs.size)
        engine.onVideoConfig(config.copy(generation = 2u))
        assertEquals(2, codecs.size)
    }

    @Test fun rebuildAfterException() {
        codecs.single().fail = true
        engine.onFrame(key)
        assertTrue(codecs.first().stopped)
        assertEquals(1L, engine.decoderResets)
        assertEquals(2, requests)
        engine.onFrame(key.copy(isKeyframe = false))
        assertTrue(codecs.last().flags.isEmpty())
    }

    @Test fun inputStarvation() {
        codecs.single().input = -1
        repeat(3) { engine.onFrame(key) }
        assertTrue(codecs.first().stopped)
        assertEquals(2, requests)
    }

    @Test fun drainLatest() {
        codecs.single().outputs.addAll(listOf(-2, 0, 3, 4))
        engine.onFrame(key)
        assertEquals(listOf(0 to false, 3 to false, 4 to true), codecs.single().rendered)
    }

    @Test fun h264AndHevc() {
        val prefix = byteArrayOf(0, 0, 0, 1)
        val avc = codecs.single().csd
        assertArrayEquals(prefix + 7.toByte(), avc[0])
        assertArrayEquals(prefix + 8.toByte(), avc[1])
        val hevc = config.copy(codec = FfiCodec.HEVC, parameterSets = config.parameterSets.copy(vps = byteArrayOf(6)))
        assertArrayEquals(prefix + 6.toByte() + avc[0] + avc[1], codecSpecificData(hevc).single())
    }
}
