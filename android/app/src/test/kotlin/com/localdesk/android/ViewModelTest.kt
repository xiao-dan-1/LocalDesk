package com.localdesk.android

import com.localdesk.android.input.*
import com.localdesk.android.video.*
import com.localdesk.android.session.resolveTarget
import com.localdesk.android.storage.*
import com.localdesk.android.ui.errorText
import kotlinx.coroutines.*
import kotlinx.coroutines.test.*
import org.junit.*
import org.junit.Assert.*
import org.junit.rules.TemporaryFolder
import uniffi.localdesk_ffi.*
import java.io.File

@OptIn(ExperimentalCoroutinesApi::class)
class ViewModelTest {
    @get:Rule val folder = TemporaryFolder()
    private val main = StandardTestDispatcher()
    private val disk by lazy { AtomicFileByteStore(File(folder.root, "known_hosts.enc")) }
    private val store by lazy { EncryptedKnownHostStore(disk, JvmAesGcmSecretBox()) }
    private val calls = mutableListOf<String>()
    private lateinit var consumer: FfiSessionConsumer
    private var bytes = 0uL
    private val native = object : FfiSessionClient(NoHandle) {
        override fun requestRecovery(afterSeq: ULong?) = calls.add("recovery $afterSeq")
        override fun requestKeyframe() = calls.add("manual")
        override fun phase() = FfiSessionPhase.Connected(false, null)
        override fun snapshotStats() = FfiSessionStats(0u, bytes, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u, 0u)
        override fun sendMouseMove(x: Float, y: Float) = calls.add("move $x")
        override fun sendMouseWheel(dx: Int, dy: Int) = calls.add("wheel $dx $dy")
        override fun sendMouseButton(button: FfiMouseButton, pressed: Boolean, x: Float?, y: Float?) =
            calls.add("button $pressed")
        override fun releaseAllInputs() = calls.add("release")
        override fun enterBackground() = calls.add("pause")
        override fun enterForeground() = calls.add("resume")
        override fun reconnectNow() = calls.add("reconnect")
        override fun closeSession() { calls += "close" }
        override fun waitStopped(timeoutMs: ULong) = calls.add("wait")
        override fun destroy() { calls += "destroy" }
    }
    private val model by lazy {
        LocalDeskViewModel(store, main) { _, _, callback ->
            consumer = callback
            calls += "connect"
            native
        }
    }
    private val config = FfiConnectConfig("192.0.2.1:9443", null, null, null, false, true, FfiEncapsulation.ANNEX_B)
    @Before fun setup() = Dispatchers.setMain(main)
    @After fun reset() = Dispatchers.resetMain()

    private fun assertConnectFailure(failure: FfiException, expected: FfiDisconnectKind) {
        val failing = LocalDeskViewModel(store, main) { _, _, _ -> throw failure }
        main.scheduler.runCurrent()
        failing.connect(config)
        main.scheduler.runCurrent()
        assertNull(failing.desktop.value)
        assertFalse(failing.lobby.value.busy)
        assertEquals(expected, failing.lobby.value.error)
    }

    private val link = "localdesk://pair?v=1&addr=192.0.2.1%3A9443&fp=" + "Ab".repeat(32)

    @Test fun pairingJnaRoundTripAndRedactedRejection() {
        val info = parsePairingUri("$link&name=lab&token=private%2B")
        assertEquals("private+", info.token)
        assertEquals("lab", info.alias)
        assertEquals("ab".repeat(32), info.fingerprint)
        assertEquals(config.address, info.address)
        val failure = runCatching { parsePairingUri("$link&token=private&v=1") }.exceptionOrNull()
        assertTrue(failure is FfiException.InvalidInput)
        assertFalse(failure.toString().contains("private"))
    }

    @Test fun importIsOneShotAndNeverConnects() {
        model.lobby.value
        main.scheduler.runCurrent()
        assertTrue(model.importPairingUri("$link&token=private"))
        assertEquals(ConnectDraft(config.address, "", "ab".repeat(32), false, true), model.connectDraft.value)
        assertEquals("private", model.consumePendingSecret())
        assertNull(model.consumePendingSecret())
        assertTrue(model.importPairingUri("$link&token=private"))
        assertTrue(model.importPairingUri(link))
        assertNull(model.pendingSecret.value)
        assertTrue(model.importNotice.value.orEmpty().contains("补充"))
        model.clearImportFeedback()
        assertNull(model.importNotice.value)
        assertNull(model.desktop.value)
        assertTrue(calls.isEmpty())
    }

    @Test fun invalidImportPreservesDraftAndHidesFailure() {
        val vm = LocalDeskViewModel(store, main, parsePairingUri = { error(it) })
        val saved = ConnectDraft("lab")
        vm.updateDraft(saved)
        assertFalse(vm.importPairingUri("private"))
        assertEquals(saved, vm.connectDraft.value)
        assertNotNull(vm.importError.value)
        assertFalse(vm.importError.value.orEmpty().contains("private"))
        assertNull(vm.pendingSecret.value)
        assertNull(vm.desktop.value)
    }

    @Test fun importCannotInterruptSession() {
        model.lobby.value
        main.scheduler.runCurrent()
        model.connect(config)
        val current = checkNotNull(model.desktop.value)
        assertFalse(model.importPairingUri("$link&token=private"))
        assertSame(current, model.desktop.value)
        assertNull(model.pendingSecret.value)
        assertNotNull(model.importError.value)
        model.disconnect()
        main.scheduler.advanceUntilIdle()
    }

    @Test fun automaticRecoveryAndExplicitRefresh() {
        model.lobby.value
        main.scheduler.runCurrent()
        model.connect(config)
        val desktop = checkNotNull(model.desktop.value)
        // Replace only the platform codec. Retain Desktop's real callback and FFI wiring.
        val codec = RecordingCodec()
        val factory: () -> HardwareDecoderAdapter = { codec }
        VideoDecoderEngine::class.java.getDeclaredField("factory").apply {
            isAccessible = true
            set(desktop.video, factory)
        }
        try {
            consumer.onVideoConfig(FfiVideoConfig(1u, FfiCodec.H264, FfiChroma.YUV420, 1920u, 1080u,
                false, FfiEncapsulation.ANNEX_B, "", byteArrayOf(), FfiParameterSets(null, byteArrayOf(7), byteArrayOf(8))))
            desktop.video.surfaceCreated(OutputSurface { true })
            codec.input = -1
            consumer.onFrame(FfiEncodedFrame(1u, 42u, 1920u, 1080u, FfiCodec.H264, FfiChroma.YUV420,
                true, 1u, byteArrayOf(5)))
            main.scheduler.runCurrent()
            assertEquals(listOf("connect", "recovery null", "recovery 42"), calls)
            assertEquals(0, calls.count { it == "manual" })
            desktop.refreshFrame()
            assertEquals("manual", calls.last())
            assertEquals(1, calls.count { it == "manual" })
        } finally {
            model.disconnect()
            main.scheduler.advanceUntilIdle()
        }
    }

    @Test fun synchronousStoreFailure() {
        assertConnectFailure(FfiException.KnownHostStore("store"), FfiDisconnectKind.KNOWN_HOST_STORE)
    }

    @Test fun synchronousInvalidInput() {
        assertConnectFailure(FfiException.InvalidInput("address"), FfiDisconnectKind.PROTOCOL_ERROR)
    }

    @Test fun synchronousInternalFailure() {
        assertConnectFailure(FfiException.Internal("internal"), FfiDisconnectKind.PROTOCOL_ERROR)
    }

    @Test fun failClosedLobbyAndReset() {
        disk.writeAtomic(byteArrayOf(0))
        assertTrue(model.lobby.value.busy)
        main.scheduler.runCurrent()
        assertEquals(FfiDisconnectKind.KNOWN_HOST_STORE, model.lobby.value.error)
        model.connect(config)
        assertTrue(calls.isEmpty())
        model.reset()
        main.scheduler.runCurrent()
        assertNull(model.lobby.value.error)
    }

    @Test fun savedHostForget() {
        store.save(listOf(FfiKnownHostEntry(config.address, "f".repeat(64), "test-only", null)))
        assertTrue(model.lobby.value.busy)
        main.scheduler.runCurrent()
        assertEquals(config.address, model.lobby.value.hosts.single().address)
        model.forget(config.address)
        main.scheduler.runCurrent()
        assertTrue(model.lobby.value.hosts.isEmpty())
        assertTrue(store.load().isEmpty())
    }

    @Test fun rotationAndEviction() {
        assertTrue(model.lobby.value.busy)
        main.scheduler.runCurrent()
        model.connect(config)
        val desktop = checkNotNull(model.desktop.value)
        consumer.onEvent(FfiSessionEvent.Connected(1u))
        main.scheduler.runCurrent()
        assertEquals("已连接", desktop.state.value.status)
        model.stop(true)
        model.start()
        assertSame(desktop, model.desktop.value)
        assertEquals(listOf("connect"), calls)
        desktop.shortcut("ControlLeft")
        model.stop(false)
        assertTrue(desktop.state.value.sticky.isEmpty())
        model.start()
        assertEquals(listOf("release", "pause", "resume"), calls.takeLast(3))
        consumer.onEvent(FfiSessionEvent.Ended(FfiDisconnectKind.EVICTED_BY_TAKEOVER))
        main.scheduler.advanceUntilIdle()
        assertNull(model.desktop.value)
        assertEquals(FfiDisconnectKind.EVICTED_BY_TAKEOVER, model.lobby.value.error)
        assertEquals(1, calls.count { it == "connect" })
        assertEquals(listOf("close", "wait", "destroy"), calls.takeLast(3))
    }

    @Test fun distinctErrors() {
        assertEquals(FfiDisconnectKind.entries.size, FfiDisconnectKind.entries.map(::errorText).distinct().size)
    }

    @Test fun clipboardEcho() {
        val echo = ClipboardEchoFilter()
        assertTrue(echo.accept(Clip.Text("你好")))
        assertFalse(echo.accept(Clip.Text("你好")))
        assertTrue(echo.accept(Clip.Png(byteArrayOf(42))))
        assertFalse(echo.accept(Clip.Png(byteArrayOf(42))))
        assertTrue(echo.accept(Clip.Text("你好")))
    }

    @Test fun failedConnectionRetainsOnlyNonSecretDraftAndSensitivity() {
        val draft = ConnectDraft("192.0.2.1", "Desk", "ab".repeat(32), false, true)
        model.updateDraft(draft)
        main.scheduler.runCurrent()
        val address = checkNotNull(resolveTarget(draft.address, emptyList()))
        assertEquals("192.0.2.1:9443", address)
        model.connect(config.copy(address = address, alias = draft.alias, token = "test-only", fingerprint = draft.pin))
        val desktop = checkNotNull(model.desktop.value)
        desktop.setSensitivity(TrackpadSensitivity.FAST)
        consumer.onEvent(FfiSessionEvent.Ended(FfiDisconnectKind.AUTH_REJECTED))
        main.scheduler.advanceUntilIdle()
        assertEquals(draft, model.connectDraft.value)
        assertEquals(FfiDisconnectKind.AUTH_REJECTED, model.lobby.value.error)
        val tofuDraft = draft.copy(pin = "", tofu = true)
        model.updateDraft(tofuDraft)
        model.connect(config.copy(tofu = true))
        assertEquals(TrackpadSensitivity.FAST, model.desktop.value?.state?.value?.sensitivity)
        model.disconnect()
        main.scheduler.advanceUntilIdle()
        assertEquals(tofuDraft, model.connectDraft.value)
    }

    private fun openDesktop(): Desktop {
        val desktop = Desktop(CoroutineScope(main), { _, _ -> fail() }, nowMs = { main.scheduler.currentTime })
        desktop.open(config, store, { _, _, _ -> native }, main)
        main.scheduler.runCurrent()
        return desktop
    }

    @Test fun remoteMetadataCannotRollBackPredictedMotion() {
        val desktop = openDesktop()
        val local = Point(.7f, .8f)
        val remote = FfiCursorSnapshot(true, true, .1f, .2f, null, 2u)
        val viewer = desktop.state.value
        desktop.onGesture(true)
        desktop.move(local)
        main.scheduler.advanceTimeBy(300)
        fun remoteUpdate() {
            desktop.onEvent(FfiSessionEvent.CursorUpdated(remote))
            main.scheduler.runCurrent()
        }
        remoteUpdate()
        assertEquals(CursorUiState(local, remote), desktop.cursor.value)
        desktop.onGesture(false)
        main.scheduler.advanceTimeBy(249)
        remoteUpdate()
        assertEquals(local, desktop.cursor.value.point)
        main.scheduler.advanceTimeBy(1)
        remoteUpdate()
        assertEquals(Point(.1f, .2f), desktop.cursor.value.point)
        assertSame(viewer, desktop.state.value)
        desktop.close(FfiDisconnectKind.LOCAL_CLOSE)
        main.scheduler.advanceUntilIdle()
    }

    @Test fun motionFlushesBeforeBarriersAndAtRest() {
        val desktop = openDesktop()
        fun move(x: Float) = desktop.move(Point(x, .5f))
        move(.1f)
        move(.2f)
        move(.3f)
        assertEquals(listOf("move 0.1"), calls)
        desktop.wheel(1, -1)
        move(.4f)
        desktop.button(FfiMouseButton.LEFT, true, Point(.4f, .5f))
        move(.5f)
        desktop.releaseAllInputs()
        move(.6f)
        main.scheduler.advanceTimeBy(6)
        main.scheduler.runCurrent()
        assertEquals(listOf("move 0.1", "move 0.3", "wheel 1 -1", "move 0.4", "button true",
            "move 0.5", "release", "move 0.6"), calls)
        desktop.close(FfiDisconnectKind.LOCAL_CLOSE)
        main.scheduler.advanceUntilIdle()
    }

    @Test fun bitrateUsesDeltasAndReconnectResetsSampling() {
        val desktop = openDesktop()
        fun sample(value: ULong) {
            bytes = value
            main.scheduler.advanceTimeBy(1000)
            main.scheduler.runCurrent()
        }
        sample(500_000u)
        assertNull(desktop.state.value.bitrateKbps)
        sample(1_500_000u)
        assertEquals(8000.0, desktop.state.value.bitrateKbps!!, .001)
        desktop.onEvent(FfiSessionEvent.Reconnecting(1u))
        main.scheduler.runCurrent()
        assertTrue(desktop.state.value.reconnecting)
        assertTrue(desktop.reconnectNow())
        assertEquals("reconnect", calls.last())
        desktop.onEvent(FfiSessionEvent.Connected(2u))
        sample(10u)
        assertNull(desktop.state.value.bitrateKbps)
        assertFalse(desktop.state.value.reconnecting)
        desktop.close(FfiDisconnectKind.LOCAL_CLOSE)
        main.scheduler.advanceUntilIdle()
    }

    @Test fun supersededRefreshIsCancelled() {
        store.save(listOf(FfiKnownHostEntry(config.address, "f".repeat(64), "test-only", null)))
        model.reset()
        model.forget("127.0.0.1:1")
        main.scheduler.runCurrent()
        assertEquals(config.address, model.lobby.value.hosts.single().address)
    }

    @Test fun zeroVideoDimensionsAreClamped() {
        model.lobby.value
        main.scheduler.runCurrent()
        model.connect(config)
        consumer.onVideoConfig(FfiVideoConfig(1u, FfiCodec.H264, FfiChroma.YUV420, 0u, 0u,
            false, FfiEncapsulation.ANNEX_B, "", byteArrayOf(), FfiParameterSets(null, null, null)))
        val state = checkNotNull(model.desktop.value).state.value
        assertEquals(1, state.width)
        assertEquals(1, state.height)
        model.disconnect()
        main.scheduler.advanceUntilIdle()
    }

    @Test fun failedPngWriteDoesNotSuppressRetry() {
        val filter = ClipboardEchoFilter()
        val clip = Clip.Png(byteArrayOf(1))
        assertFalse(filter.accept(clip) { false })
        assertTrue(filter.accept(clip))
    }

    @Test fun providerFailureKeepsPreviousEcho() {
        val filter = ClipboardEchoFilter()
        val old = Clip.Text("prior")
        assertTrue(filter.accept(old))
        assertFalse(filter.accept(Clip.Png(byteArrayOf(2))) { throw IllegalArgumentException() })
        assertFalse(filter.accept(old))
    }

    @Test fun deniedClipboardWriteCanRetry() {
        val filter = ClipboardEchoFilter()
        val text = Clip.Text("retry")
        assertFalse(filter.accept(text) { throw SecurityException() })
        assertTrue(filter.accept(text))
    }
}
