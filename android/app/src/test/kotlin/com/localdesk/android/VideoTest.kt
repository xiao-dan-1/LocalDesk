package com.localdesk.android

import com.localdesk.android.video.*
import java.util.concurrent.*
import org.junit.*
import org.junit.Assert.*
import uniffi.localdesk_ffi.*

class RecordingCodec : HardwareDecoderAdapter {
    @Volatile var stopped = false
    var fail = false
    var input = 0
    var csd = emptyList<ByteArray>()
    val calls = mutableListOf<String>()
    val flags = mutableListOf<Int>()
    val pts = mutableListOf<Long>()
    val outputs = LinkedBlockingQueue<DequeuedOutput>()
    val waiting = CountDownLatch(1)
    val released = CountDownLatch(1)
    @Volatile var outputFailure = false
    @Volatile var draining = false
    val rendered = CopyOnWriteArrayList<Pair<Int, Boolean>>()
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
        check(index >= 0)
        pts += ptsUs
        this.flags += flags
    }
    override fun dequeueOutputBuffer(timeoutUs: Long): DequeuedOutput? {
        check(!stopped && !outputFailure)
        check(timeoutUs == 0L || timeoutUs == 10_000L)
        draining = true
        return try {
            if (timeoutUs > 0L) waiting.countDown()
            outputs.poll(timeoutUs, TimeUnit.MICROSECONDS)
        } finally {
            draining = false
        }
    }
    override fun releaseOutputBuffer(index: Int, render: Boolean) {
        check(!stopped)
        rendered += index to render
        if (render) released.countDown()
    }
    override fun stopAndRelease() { check(!stopped && !draining); stopped = true }
}

class VideoTest {
    private val surface = OutputSurface { true }
    private val config = FfiVideoConfig(1u, FfiCodec.H264, FfiChroma.YUV420, 1920u, 1080u,
        false, FfiEncapsulation.ANNEX_B, "", byteArrayOf(), FfiParameterSets(null, byteArrayOf(7), byteArrayOf(8)))
    private val key = FfiEncodedFrame(1u, 0u, 1920u, 1080u, FfiCodec.H264, FfiChroma.YUV420, true, 1u, byteArrayOf(5))
    @Volatile private var time = 0L
    private val codecs = mutableListOf<RecordingCodec>()
    private val reports = mutableListOf<ULong?>()
    private val requests get() = reports.size
    private val engine = VideoDecoderEngine({ RecordingCodec().also(codecs::add) }, { time * 1_000_000L }) { reports += it }

    @Before fun prepare() {
        engine.onVideoConfig(config)
        assertTrue(codecs.isEmpty())
        engine.surfaceCreated(surface)
        assertEquals(1, requests)
    }

    @After fun close() = engine.close()

    @Test fun delayedStaticFrameNeedsNoFurtherInput() {
        val codec = codecs.single()
        engine.onFrame(key)
        assertEquals(listOf("input(10000)", "queue"), codec.calls)
        time = 8
        codec.outputs.add(DequeuedOutput(4, codec.pts.single()))
        assertTrue(codec.released.await(1, TimeUnit.SECONDS))
        engine.surfaceDestroyed(surface)
        assertEquals(listOf(4 to true), codec.rendered)
        val metrics = engine.snapshotMetrics()
        assertEquals(1L, metrics.renderedFrames)
        assertEquals(8000L, metrics.lastDecodeLatencyUs)
        assertEquals(1f, metrics.renderedFps)
        time = 1008
        assertEquals(0f, engine.snapshotMetrics().renderedFps)
    }

    @Test fun ptsStrictlyIncreaseEvenInOneMicrosecond() {
        engine.onFrame(key.copy(captureUs = 1800000000000000uL))
        engine.onFrame(key)
        time = 7
        engine.onFrame(key)
        assertEquals(listOf(0L, 1L, 7000L), codecs.single().pts)
    }

    @Test(timeout = 2000) fun destroyJoinsBeforeReconfiguration() {
        repeat(10) {
            val codec = codecs.last()
            assertTrue(codec.waiting.await(1, TimeUnit.SECONDS))
            engine.surfaceDestroyed(surface)
            assertTrue(codec.stopped)
            engine.surfaceCreated(surface)
        }
    }

    @Test fun outputFailureRebuildsAndRequestsFreshIdr() {
        val recovered = CountDownLatch(1)
        val first = RecordingCodec()
        val second = RecordingCodec()
        val test = VideoDecoderEngine({ if (first.stopped) second else first }) { recovered.countDown() }
        try {
            test.surfaceCreated(surface)
            test.onVideoConfig(config)
            first.outputFailure = true
            assertTrue(recovered.await(1, TimeUnit.SECONDS))
            assertTrue(first.stopped)
            assertEquals(1L, test.decoderResets)
            test.onFrame(key)
            assertEquals(listOf(1), second.flags)
        } finally { test.close() }
    }

    @Test fun recoveryDoesNotThrottleAtTheCodec() {
        codecs.single().input = -1
        engine.onFrame(key.copy(seq = 77u))
        engine.onFrame(key.copy(seq = 78u))
        time = 1
        engine.onFrame(key.copy(seq = 79u))
        assertEquals(listOf(null, 77uL, 78uL, 79uL), reports)
    }

    @Test fun explicitRecoveryOnlyWhileAwaiting() {
        engine.onVideoConfig(config)
        engine.reportIfAwaiting()
        assertEquals(2, requests)
        engine.onFrame(key)
        time = 500
        engine.reportIfAwaiting()
        assertEquals(2, requests)
    }

    @Test fun decoderSelectionFiltersMimeAndSoftware() {
        val mime = "video/avc"
        val unknown = DecoderCandidate("unknown", mime, false, false, false)
        val software = unknown.copy(name = "software", softwareOnly = true)
        val hw = unknown.copy(name = "hardware", hardwareAccelerated = true)
        val low = hw.copy(name = "fast", lowLatency = true)
        assertNull(selectPreferredDecoderName(listOf(software, low.copy(mime = "video/hevc")), mime))
        assertEquals("unknown", selectPreferredDecoderName(listOf(software, unknown), mime))
        assertEquals("hardware", selectPreferredDecoderName(listOf(unknown, hw), mime))
        assertEquals("fast", selectPreferredDecoderName(listOf(unknown, hw, low), mime))
    }

    @Test fun runningDropBlocksDependentFramesUntilNextIdr() {
        val codec = codecs.single()
        val delta = key.copy(isKeyframe = false)
        engine.onFrame(key)
        codec.input = -1
        engine.onFrame(delta)
        assertEquals(2, requests)
        codec.input = 0
        time = 249L
        engine.onFrame(delta)
        assertEquals(listOf(1), codec.flags)
        assertEquals(1L, engine.droppedAwaitingKeyframe)
        assertEquals(3, requests)
        time = 250L
        engine.onFrame(delta)
        assertEquals(4, requests)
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

    @Test fun lostInlineIdrReportsEachFailureUntilRebuild() {
        engine.onVideoConfig(config)
        assertEquals(1, requests)
        val codec = codecs.last()
        codec.input = -1
        engine.onFrame(key)
        assertEquals(2, requests)
        time = 249L
        engine.onFrame(key)
        assertEquals(3, requests)
        assertFalse(codec.stopped)
        engine.onFrame(key)
        assertTrue(codec.stopped)
        assertEquals(1L, engine.decoderResets)
        assertEquals(4, requests)
    }

    @Test fun recoveryReportsPreserveFrameNumberAndUnknownSurfaceLoss() {
        codecs.single().input = -1
        engine.onFrame(key.copy(seq = ULong.MAX_VALUE))
        assertEquals(listOf(null, ULong.MAX_VALUE), reports)
    }

    @Test fun deltaBeforeIdr() {
        val delta = key.copy(isKeyframe = false)
        listOf(0L, 249L, 250L).forEach { time = it; engine.onFrame(delta) }
        assertTrue(codecs.single().flags.isEmpty())
        assertEquals(4, requests)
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
        assertEquals(4, requests)
    }

    @Test fun drainLatest() {
        val codec = RecordingCodec()
        codec.outputs.addAll(listOf(0, 3, 4).map { DequeuedOutput(it, it.toLong()) })
        val test = VideoDecoderEngine({ codec }) {}
        try {
            test.surfaceCreated(surface)
            test.onVideoConfig(config)
            assertTrue(codec.released.await(1, TimeUnit.SECONDS))
            assertEquals(listOf(0 to false, 3 to false, 4 to true), codec.rendered)
            assertEquals(2L, test.snapshotMetrics().droppedLateOutputs)
        } finally { test.close() }
    }

    @Test fun h264AndHevc() {
        val prefix = byteArrayOf(0, 0, 0, 1)
        val avc = codecs.single().csd
        assertArrayEquals(prefix + 7.toByte(), avc[0])
        assertArrayEquals(prefix + 8.toByte(), avc[1])
        val hevc = config.copy(codec = FfiCodec.HEVC, parameterSets = config.parameterSets.copy(vps = byteArrayOf(6)))
        assertArrayEquals(prefix + 6.toByte() + avc[0] + avc[1], codecSpecificData(hevc).single())
    }

    @Test(timeout = 4000) fun closeWaitsForRecoveryCallback() {
        val entered = CountDownLatch(1)
        val resume = CountDownLatch(1)
        val first = RecordingCodec().apply { outputFailure = true }
        val test = VideoDecoderEngine({ if (first.stopped) RecordingCodec() else first }) {
            entered.countDown()
            resume.await()
        }
        test.surfaceCreated(surface)
        test.onVideoConfig(config)
        assertTrue(entered.await(1, TimeUnit.SECONDS))
        val done = CountDownLatch(1)
        val worker = kotlin.concurrent.thread { test.close(); done.countDown() }
        try {
            assertFalse(done.await(100, TimeUnit.MILLISECONDS))
        } finally {
            resume.countDown()
            worker.join()
        }
        assertEquals(0L, done.count)
    }

    @Test(timeout = 3000) fun secondOutputFailureIsTerminal() {
        val failed = CountDownLatch(1)
        val test = VideoDecoderEngine({ RecordingCodec().apply { outputFailure = true } },
            onFailure = { failed.countDown() }) {}
        test.surfaceCreated(surface)
        test.onVideoConfig(config)
        assertTrue(failed.await(2, TimeUnit.SECONDS))
        test.close()
        assertEquals(2L, test.decoderResets)
    }

    @Test fun failedConfigurationReleasesCodec() {
        val codec = RecordingCodec()
        var failures = 0
        val test = VideoDecoderEngine({ codec }, onFailure = { failures++ }) {}
        test.surfaceCreated(surface)
        test.onVideoConfig(config.copy(parameterSets = FfiParameterSets(null, null, null)))
        assertTrue(codec.stopped)
        assertEquals(1, failures)
        test.close()
    }

    @Test fun closedEngineCannotRequestRecovery() {
        engine.close()
        engine.reportIfAwaiting()
        engine.surfaceCreated(surface)
        engine.onFrame(key)
        assertEquals(1, requests)
        assertTrue(codecs.single().stopped)
    }
}
