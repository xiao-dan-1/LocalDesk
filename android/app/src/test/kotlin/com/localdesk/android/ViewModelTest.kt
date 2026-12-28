package com.localdesk.android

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
    private val native = object : FfiSessionClient(NoHandle) {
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
}
