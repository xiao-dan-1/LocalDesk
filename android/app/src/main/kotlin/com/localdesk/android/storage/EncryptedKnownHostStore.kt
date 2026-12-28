package com.localdesk.android.storage

import java.io.*
import java.nio.file.*
import javax.crypto.Cipher
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import uniffi.localdesk_ffi.*

interface SecretBox {
    fun encrypt(plaintext: ByteArray): ByteArray
    fun decrypt(ciphertext: ByteArray): ByteArray
}

abstract class AesGcmSecretBox : SecretBox {
    protected abstract fun key(create: Boolean): SecretKey

    private val header = "LDKH".toByteArray() + byteArrayOf(1, 12)

    final override fun encrypt(plaintext: ByteArray): ByteArray {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key(true))
        check(cipher.iv.size == 12)
        cipher.updateAAD(header)
        val body = cipher.doFinal(plaintext)
        check(body.size == plaintext.size + 16)
        return header + cipher.iv + body
    }

    final override fun decrypt(ciphertext: ByteArray): ByteArray {
        require(ciphertext.size >= 34 && ciphertext.copyOfRange(0, 6).contentEquals(header))
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, key(false), GCMParameterSpec(128, ciphertext, 6, 12))
        cipher.updateAAD(header)
        return cipher.doFinal(ciphertext, 18, ciphertext.size - 18)
    }
}

interface AtomicByteStore {
    fun read(): ByteArray?
    fun writeAtomic(bytes: ByteArray)
    fun delete()
}

class AtomicFileByteStore(private val file: File) : AtomicByteStore {
    override fun read(): ByteArray? = try {
        Files.readAllBytes(file.toPath())
    } catch (_: NoSuchFileException) {
        null
    }

    override fun writeAtomic(bytes: ByteArray) {
        val tmp = File.createTempFile("ldkh", ".tmp", file.absoluteFile.parentFile)
        try {
            tmp.outputStream().use {
                it.write(bytes)
                it.fd.sync()
            }
            Files.move(tmp.toPath(), file.toPath(), StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
        } finally {
            tmp.delete()
        }
    }

    override fun delete() {
        Files.deleteIfExists(file.toPath())
    }
}

class EncryptedKnownHostStore(private val disk: AtomicByteStore, private val box: SecretBox) : FfiKnownHostStore {
    private val schemaVersion = 1

    private inline fun <T> guarded(block: () -> T): T = try {
        block()
    } catch (e: Exception) {
        throw FfiException.KnownHostStore("Host database unavailable (${e.javaClass.simpleName})")
    }

    private fun validated(entries: List<FfiKnownHostEntry>): List<FfiKnownHostEntry> {
        val seen = mutableSetOf<String>()
        require(entries.size <= 4096)
        return entries.map {
            require(it.address.isNotBlank() && seen.add(it.address))
            require(it.fingerprint.matches(Regex("[a-fA-F0-9]{64}")))
            require(it.token.isNotEmpty() && it.token.none { c -> c.isWhitespace() || c.isISOControl() })
            it.copy(fingerprint = it.fingerprint.lowercase())
        }
    }

    @Synchronized
    override fun load(): List<FfiKnownHostEntry> = guarded {
        val bytes = disk.read() ?: return@guarded emptyList()
        DataInputStream(box.decrypt(bytes).inputStream()).use { input ->
            require(input.readInt() == schemaVersion)
            val count = input.readInt()
            require(count in 0..4096)
            val entries = List(count) {
                FfiKnownHostEntry(input.readUTF(), input.readUTF(), input.readUTF(), when (input.readByte().toInt()) {
                    0 -> null
                    1 -> input.readUTF()
                    else -> error("invalid alias marker")
                })
            }
            require(input.read() == -1)
            validated(entries)
        }
    }

    @Synchronized
    override fun save(entries: List<FfiKnownHostEntry>) = guarded {
        // Refuse to overwrite pins if the file changed to unreadable during pairing.
        load()
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { out ->
            out.writeInt(schemaVersion)
            out.writeInt(entries.size)
            validated(entries).forEach {
                out.writeUTF(it.address)
                out.writeUTF(it.fingerprint)
                out.writeUTF(it.token)
                out.writeBoolean(it.alias != null)
                it.alias?.let(out::writeUTF)
            }
        }
        disk.writeAtomic(box.encrypt(bytes.toByteArray()))
    }

    @Synchronized
    fun forgetHost(address: String) = save(load().filterNot { it.address == address })

    @Synchronized
    fun resetCorruptedStore() = guarded { disk.delete() }
}
