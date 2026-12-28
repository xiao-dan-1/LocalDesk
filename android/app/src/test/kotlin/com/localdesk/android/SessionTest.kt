package com.localdesk.android

import com.localdesk.android.session.*
import kotlinx.coroutines.*
import org.junit.*
import org.junit.Assert.*
import uniffi.localdesk_ffi.*

class SessionTest : NativeSessionClient {
    private val calls = mutableListOf<String>()
    private val owner = Thread.currentThread()
    private var closer: Thread? = null
    private val session = SessionController(this, { calls += "clear" }, { calls += "video" })
    override fun enterBackground() = calls.add("background")
    override fun enterForeground() = calls.add("foreground")
    override fun closeSession() { closer = Thread.currentThread(); calls += "close" }
    override fun waitStopped(timeoutMs: ULong) = calls.add("wait $timeoutMs")
    override fun destroy() { calls += "destroy" }

    @Test fun rotation() {
        session.onStop(true)
        session.onStart()
        assertTrue(calls.isEmpty())
    }
    @Test fun pauseResume() {
        session.onStart()
        repeat(2) { session.onStop(false) }
        repeat(2) { session.onStart() }
        assertEquals(listOf("clear", "background", "foreground"), calls)
    }
    @Test fun takeoverIsTerminal() = runBlocking {
        session.onEnded(FfiDisconnectKind.EVICTED_BY_TAKEOVER).join()
        session.onStart()
        session.disconnect().join()
        assertEquals(FfiDisconnectKind.EVICTED_BY_TAKEOVER, session.terminalKind)
        assertEquals(listOf("clear", "close", "wait 2000", "video", "destroy"), calls)
        assertNotSame(owner, closer)
    }
    @Test fun inputsAreNumericSocketAddresses() {
        assertEquals("192.0.2.2:9876", normalizeAddress(" 192.0.2.2 "))
        assertEquals("[::1]:9876", normalizeAddress("::1"))
        assertEquals("[::1]:1", normalizeAddress("[::1]:1"))
        for (invalid in listOf("", "invalid", "1.2.3.4:0", "1.2.3.4:65536", "256.1.2.3", "[::1]:")) {
            assertNull(normalizeAddress(invalid))
        }
    }
}
