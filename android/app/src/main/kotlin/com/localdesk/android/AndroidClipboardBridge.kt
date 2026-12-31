package com.localdesk.android

import android.content.*
import androidx.core.content.FileProvider
import kotlinx.coroutines.*
import java.io.*
import java.security.MessageDigest

sealed interface Clip {
    data class Text(val value: String) : Clip
    class Png(val bytes: ByteArray) : Clip
}

class ClipboardEchoFilter {
    private var last: Clip? = null
    fun accept(clip: Clip, publish: () -> Boolean = { true }): Boolean {
        val prior = last
        if (clip == prior || (clip is Clip.Png && prior is Clip.Png && clip.bytes.contentEquals(prior.bytes))) return false
        try {
            if (!publish()) return false
        } catch (_: SecurityException) {
            return false
        } catch (_: IllegalArgumentException) {
            return false
        }
        last = clip
        return true
    }
}

/** Only runs for an explicitly enabled, resumed viewer. Never coerce arbitrary URIs to text. */
class AndroidClipboardBridge(
    private val context: Context,
    private val scope: CoroutineScope,
    private val send: (Clip) -> Unit,
) : ClipboardManager.OnPrimaryClipChangedListener {
    private val clipboard = checkNotNull(context.getSystemService(ClipboardManager::class.java))
    private val echo = ClipboardEchoFilter()
    private val authority = "${context.packageName}.clips"
    private val maxPng = 16 * 1024 * 1024
    private var pending: Job? = null
    fun start() = clipboard.addPrimaryClipChangedListener(this)
    fun stop() {
        pending?.cancel()
        clipboard.removePrimaryClipChangedListener(this)
    }

    override fun onPrimaryClipChanged() {
        val data = clipboard.primaryClip ?: return
        if (data.itemCount == 0) return
        val item = data.getItemAt(0)
        pending?.cancel()
        pending = scope.launch {
            val text = item.text?.toString()
            val clip = when {
                text != null && text.isNotEmpty() && text.toByteArray().size <= 256 * 1024 -> Clip.Text(text)
                data.description.hasMimeType("image/png") -> {
                    val uri = item.uri ?: return@launch
                    if (uri.scheme != "content" || uri.authority == authority) return@launch
                    val png = withContext(Dispatchers.IO) {
                        try {
                            context.contentResolver.openInputStream(uri)?.use { readPng(it) }
                        } catch (_: SecurityException) { null } catch (_: IOException) { null }
                    } ?: return@launch
                    Clip.Png(png)
                }
                else -> return@launch
            }
            if (echo.accept(clip)) send(clip)
        }
    }

    private fun readPng(input: InputStream): ByteArray? {
        val bytes = ByteArrayOutputStream()
        val buffer = ByteArray(8192)
        while (true) {
            val n = input.read(buffer)
            if (n < 0) break
            if (n == 0 || n + bytes.size() > maxPng) return null
            bytes.write(buffer, 0, n)
        }
        val payload = bytes.toByteArray()
        return payload.takeIf { it.copyOf(8).contentEquals(byteArrayOf(-119, 80, 78, 71, 13, 10, 26, 10)) }
    }

    suspend fun receive(clip: Clip) {
        pending?.cancel()
        val data = when (clip) {
            is Clip.Text -> ClipData.newPlainText("LocalDesk", clip.value)
            is Clip.Png -> withContext(Dispatchers.IO) {
                try {
                    val dir = File(context.cacheDir, "clipboard").apply { mkdirs() }
                    val digest = MessageDigest.getInstance("SHA-256").digest(clip.bytes)
                    val name = digest.joinToString("") { "%02x".format(it) }
                    val file = File(dir, "$name.png")
                    file.writeBytes(clip.bytes)
                    dir.listFiles()?.filter { it != file }?.forEach { it.delete() }
                    ClipData.newUri(context.contentResolver, "LocalDesk", FileProvider.getUriForFile(context, authority, file))
                } catch (_: IOException) { null }
                  catch (_: IllegalArgumentException) { null }
                  catch (_: SecurityException) { null }
            }
        }
        echo.accept(clip) {
            if (data == null) return@accept false
            clipboard.setPrimaryClip(data)
            true
        }
    }
}
