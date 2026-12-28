package com.localdesk.android

import com.localdesk.android.storage.*
import java.io.*
import javax.crypto.KeyGenerator
import org.junit.*
import org.junit.Assert.*
import org.junit.rules.TemporaryFolder
import uniffi.localdesk_ffi.*

class JvmAesGcmSecretBox : AesGcmSecretBox() {
    private val secret = KeyGenerator.getInstance("AES").apply { init(256) }.generateKey()
    override fun key(create: Boolean) = secret
}

class StorageTest {
    @get:Rule val temp = TemporaryFolder()
    private val box = JvmAesGcmSecretBox()
    private val disk by lazy { AtomicFileByteStore(File(temp.root, "known_hosts.enc")) }
    private val store by lazy { EncryptedKnownHostStore(disk, box) }
    private val entry = FfiKnownHostEntry("192.0.2.1:9443", "AB".repeat(32), "test-only", "桌面")

    @Test fun roundTripAndFreshIv() {
        assertTrue(store.load().isEmpty())
        store.save(listOf(entry))
        val before = disk.read()!!
        assertArrayEquals("LDKH".toByteArray() + byteArrayOf(1, 12), before.copyOf(6))
        assertFalse(String(before).contains(entry.token))
        store.save(listOf(entry))
        assertFalse(before.copyOf(18).contentEquals(disk.read()!!.copyOf(18)))
        assertEquals(entry.copy(fingerprint = entry.fingerprint.lowercase()), store.load().single())
        store.forgetHost(entry.address)
        assertTrue(store.load().isEmpty())
    }

    private fun corrupt(mutate: (ByteArray) -> ByteArray) {
        store.save(listOf(entry))
        disk.writeAtomic(mutate(disk.read()!!))
        assertThrows(FfiException.KnownHostStore::class.java) { store.load() }
        assertThrows(FfiException.KnownHostStore::class.java) { store.save(emptyList()) }
        store.resetCorruptedStore()
        assertNull(disk.read())
    }

    @Test fun bitFlip() = corrupt { it.apply { this[19] = (this[19].toInt() xor 1).toByte() } }
    @Test fun truncated() = corrupt { it.copyOf(it.size - 1) }
    @Test fun invalidHeader() {
        for (i in listOf(0, 4, 5)) corrupt { it.apply { this[i] = 0 } }
    }
    @Test fun rotatedKey() {
        store.save(listOf(entry))
        assertThrows(FfiException.KnownHostStore::class.java) {
            EncryptedKnownHostStore(disk, JvmAesGcmSecretBox()).load()
        }
    }

    @Test fun rejectDuplicateOrInvalidEntries() {
        for (bad in listOf(entry.copy(address = ""), entry.copy(token = "a b"),
            entry.copy(token = "a\u0000"), entry.copy(fingerprint = "xx"))) {
            assertThrows(FfiException.KnownHostStore::class.java) { store.save(listOf(bad)) }
        }
        assertThrows(FfiException.KnownHostStore::class.java) { store.save(listOf(entry, entry)) }
    }

    @Test fun authenticatedMalformedPayload() {
        store.save(listOf(entry))
        val bytes = box.decrypt(disk.read()!!)
        val duplicate = (bytes + bytes.drop(8).toByteArray()).apply { this[7] = 2 }
        for (bad in listOf(duplicate, bytes + 0.toByte(), bytes.copyOf(10), bytes.copyOf().apply { this[3] = 2 })) {
            disk.writeAtomic(box.encrypt(bad))
            assertThrows(FfiException.KnownHostStore::class.java) { store.load() }
        }
    }

    @Test fun manifestPolicy() {
        val manifest = File("src/main/AndroidManifest.xml").readText()
        assertTrue(manifest.contains("android:allowBackup=\"false\""))
        assertTrue(manifest.contains("android:usesCleartextTraffic=\"false\""))
    }
}
