package com.localdesk.android

import com.localdesk.android.session.*
import org.junit.Test
import org.junit.Assert.*

class AddressTest {
    @Test fun defaultPortIs9443() {
        assertEquals(9443, DEFAULT_HOST_PORT)
        assertEquals("192.0.2.1:9443", normalizeAddress("192.0.2.1"))
    }

    @Test fun ipv6DefaultPort() {
        assertEquals("[::1]:9443", normalizeAddress("::1"))
    }

    @Test fun explicitPortWins() {
        assertEquals("192.0.2.1:1", normalizeAddress("192.0.2.1:1"))
    }

    @Test fun aliasesIgnoreCase() {
        assertEquals("192.0.2.1:9443", resolveTarget("OFFICE", listOf(SavedHostEntry("192.0.2.1", "Office"))))
    }

    @Test fun unknownAliasIsRejected() {
        assertNull(resolveTarget("office", emptyList()))
    }

    @Test fun malformedAddressRejected() {
        assertNull(normalizeAddress("256.1.1.1"))
    }

    @Test fun invalidPortRejected() {
        assertNull(normalizeAddress("192.0.2.1:0"))
    }

    @Test fun ipv6BracketsArePreserved() {
        assertEquals("[::1]:7", normalizeAddress("[::1]:7"))
    }

    @Test fun whitespaceIsTrimmed() {
        assertEquals("192.0.2.1:9443", normalizeAddress(" 192.0.2.1 "))
    }

    @Test fun aliasAddressCanHavePort() {
        assertEquals("192.0.2.1:7", resolveTarget("lab", listOf(SavedHostEntry("192.0.2.1:7", "lab"))))
    }

    @Test fun ambiguousAliasRejectedAndNumericTargetWins() {
        val hosts = listOf(SavedHostEntry("192.0.2.2", "Lab"), SavedHostEntry("192.0.2.3", "LAB"),
            SavedHostEntry("192.0.2.4", "192.0.2.1"))
        assertNull(resolveTarget("lab", hosts))
        assertEquals("192.0.2.1:9443", resolveTarget("192.0.2.1", hosts))
    }
}
