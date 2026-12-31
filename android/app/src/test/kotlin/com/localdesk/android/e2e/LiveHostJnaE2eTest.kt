package com.localdesk.android.e2e

import com.localdesk.android.JvmAesGcmSecretBox
import com.localdesk.android.RecordingCodec
import com.localdesk.android.storage.*
import com.localdesk.android.video.*
import java.io.File
import java.io.IOException
import java.net.*
import java.util.concurrent.*
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlin.concurrent.thread
import org.junit.*
import org.junit.rules.TemporaryFolder
import uniffi.localdesk_ffi.*

class LiveHostJnaE2eTest {
    @get:Rule val home = TemporaryFolder()

    private class Consumer : FfiSessionConsumer {
        private val queue = LinkedBlockingQueue<Any>()
        override fun onStreamReset(reset: FfiStreamReset) { queue.add(reset) }
        override fun onVideoConfig(config: FfiVideoConfig) { queue.add(config) }
        override fun onFrame(frame: FfiEncodedFrame) { queue.add(frame) }
        override fun onEvent(event: FfiSessionEvent) {
            if (event is FfiSessionEvent.Ended || event is FfiSessionEvent.Connected ||
                event is FfiSessionEvent.Reconnecting) queue.add(event)
        }
        fun receive(): Any = checkNotNull(queue.poll(8, TimeUnit.SECONDS)) { "Timed out waiting for FFI" }
        fun discardVideo() {
            queue.removeIf { it is FfiEncodedFrame || it is FfiVideoConfig }
        }
    }

    @Test(timeout = 60000)
    fun liveNvenc() {
        val bin = System.getProperty("localdesk.e2e.hostBin")
        Assume.assumeTrue(bin != null || java.lang.Boolean.getBoolean("localdesk.e2e.required"))
        check(!bin.isNullOrBlank() && File(bin).canExecute()) { "Missing required hostBin" }
        val requireHw = (System.getProperty("localdesk.e2e.requireHw") ?: "true").toBooleanStrict()
        val dir = home.root.absolutePath
        val host = ProcessBuilder(bin, "host", "--bind", "127.0.0.1:0", "--source", "synthetic",
            "--width", "1920", "--height", "1080", "--encoder", if (requireHw) "auto" else "x264", "--chroma", "444",
            "--ephemeral", "--log-dir", dir, "--log-level", "info")
            .directory(home.root).redirectErrorStream(true).apply {
                environment()["HOME"] = dir
                environment()["XDG_CONFIG_HOME"] = dir
            }.start()
        val addr = CompletableFuture<String>()
        val secret = CompletableFuture<String>()
        val reader = thread(isDaemon = true) {
            try {
                host.inputStream.bufferedReader().useLines { lines ->
                    lines.forEach {
                        if ("listening on 127.0.0.1:" in it) addr.complete(Regex("127\\.0\\.0\\.1:[0-9]+").find(it)!!.value)
                        if (it.startsWith("Pairing Token: ")) secret.complete(it.substringAfter(": ").trim())
                    }
                }
            } catch (e: IOException) {
                // destroy() may close stdout while the reader is draining it.
                addr.completeExceptionally(e)
                secret.completeExceptionally(e)
            }
        }
        try {
            val address = addr.get(12, TimeUnit.SECONDS)
            val token = secret.get(5, TimeUnit.SECONDS)
            check(token.isNotBlank())
            val box = JvmAesGcmSecretBox()
            val disk = AtomicFileByteStore(File(home.root, "known_hosts.enc"))
            val store = EncryptedKnownHostStore(disk, box)
            val cfg = FfiConnectConfig(address, null, token, null, true, true, FfiEncapsulation.ANNEX_B)
            val bad = Consumer()
            val rejected = FfiSessionClient.connect(cfg.copy(token = token + "x"), store, bad)
            try {
                val event = bad.receive()
                check(event is FfiSessionEvent.Ended && event.kind == FfiDisconnectKind.AUTH_REJECTED)
                check(store.load().isEmpty())
                println("Wrong token: AUTH_REJECTED, no pin written")
            } finally {
                shutdown(rejected)
            }
            stream(cfg, store)
            val reloaded = EncryptedKnownHostStore(disk, box)
            check(reloaded.load().single().token == token && !String(disk.read()!!).contains(token))
            stream(cfg.copy(tofu = false, token = null), reloaded)
            println("Encrypted pin reloaded, tokenless reconnect and clean shutdown PASS")
            backgroundTimeout(cfg)
        } finally {
            host.destroy()
            if (!host.waitFor(4, TimeUnit.SECONDS)) host.destroyForcibly().waitFor()
            reader.join(1000)
        }
        // Welcome carries the initial encoder label. Verify the negotiated encoder at
        // the Host, excluding its smaller startup probes and its initial HEVC stream.
        val encoder = if (requireHw) "native_h264_nvenc" else "libx264"
        val initialized = home.root.walkTopDown().filter { it.isFile && ".log" in it.name }.any { log ->
            log.useLines { lines ->
                lines.any { line ->
                    "width=1920 height=1080" in line && encoder in line &&
                        if (requireHw) "initialized native NVENC" in line && "ir=false" in line
                        else "initialized video encoder" in line
                }
            }
        }
        check(initialized) { "Host did not initialize $encoder at stream resolution" }
        println("Host verified $encoder 1920x1080 requireHw=$requireHw")
    }

    // Only the ephemeral loopback host is reachable through this relay. Dropping both
    // directions exercises the real QUIC idle timeout without changing device networking.
    private fun backgroundTimeout(cfg: FfiConnectConfig) {
        val host = InetSocketAddress("127.0.0.1", cfg.address.substringAfterLast(':').toInt())
        val relay = DatagramSocket(InetSocketAddress("127.0.0.1", 0))
        val blocked = AtomicBoolean(false)
        val attempts = AtomicInteger()
        val forwarder = thread(isDaemon = true, name = "test-loopback") {
            var peer: SocketAddress? = null
            val buffer = ByteArray(65535)
            try {
                while (!relay.isClosed) {
                    val packet = DatagramPacket(buffer, buffer.size)
                    relay.receive(packet)
                    if (blocked.get()) continue
                    val source = packet.socketAddress
                    if (source == host) {
                        packet.socketAddress = peer ?: continue
                    } else {
                        if (peer != source) attempts.incrementAndGet()
                        peer = source
                        packet.socketAddress = host
                    }
                    relay.send(packet)
                }
            } catch (e: SocketException) {
                if (!relay.isClosed) throw e
            }
        }
        try {
            val store = EncryptedKnownHostStore(AtomicFileByteStore(File(home.root, "resume.enc")), JvmAesGcmSecretBox())
            val events = Consumer()
            val remote = cfg.copy(address = "127.0.0.1:${relay.localPort}")
            val client = FfiSessionClient.connect(remote, store, events)
            try {
                fun awaitIdr(generation: ULong) {
                    var connected = false
                    var idr = false
                    while (!connected || !idr) {
                        when (val event = events.receive()) {
                            is FfiSessionEvent.Connected -> {
                                check(event.generation == generation)
                                connected = true
                            }
                            is FfiSessionEvent.Ended -> error("Unexpected end: ${event.kind}")
                            is FfiSessionEvent.Reconnecting -> check(generation == 2uL && event.attempt == 1u)
                            is FfiEncodedFrame -> if (event.generation == generation && event.isKeyframe) {
                                check(analyzeAnnexb(event.codec, event.payload).isKeyframe)
                                idr = true
                            }
                        }
                    }
                }
                awaitIdr(1u)
                check(client.enterBackground())
                blocked.set(true)
                val disconnected = System.nanoTime()
                val paused = FfiSessionPhase.Reconnecting("PAUSED IN BACKGROUND")
                while (client.phase() != paused) {
                    check(System.nanoTime() - disconnected < 20_000_000_000L) { "No background pause after timeout" }
                    Thread.sleep(20)
                }
                val timeoutMs = (System.nanoTime() - disconnected) / 1_000_000
                check(!client.reconnectNow())
                blocked.set(false)
                Thread.sleep(1200)
                check(client.phase() == paused && attempts.get() == 1)
                val start = System.nanoTime()
                check(client.enterForeground())
                awaitIdr(2u)
                val elapsed = (System.nanoTime() - start) / 1_000_000
                check(elapsed < 1000) { "Foreground recovery took $elapsed ms" }
                println("QUIC timeout ${timeoutMs}ms, no background redial for 1200ms, generation 2 Connected + IDR ${elapsed}ms")
            } finally {
                shutdown(client)
            }
        } finally {
            relay.close()
            forwarder.join(1000)
            check(!forwarder.isAlive)
        }
    }

    private fun shutdown(client: FfiSessionClient) {
        try {
            client.closeSession()
            check(client.waitStopped(2000uL))
            check(client.phase() == FfiSessionPhase.Closed)
        } finally {
            client.destroy()
        }
    }

    private fun stream(cfg: FfiConnectConfig, store: FfiKnownHostStore) {
        val consumer = Consumer()
        val client = FfiSessionClient.connect(cfg, store, consumer)
        val codecs = mutableListOf<RecordingCodec>()
        val engine = VideoDecoderEngine({ RecordingCodec().also(codecs::add) }) { client.requestRecovery(it) }
        engine.surfaceCreated(OutputSurface { true })
        var connected = false
        var negotiated = false
        var configured = false
        var frames = 0
        try {
            while (frames < 35) {
                when (val item = consumer.receive()) {
                    is FfiSessionEvent.Connected -> connected = true
                    is FfiSessionEvent.Ended -> error("Unexpected end: ${item.kind}")
                    is FfiSessionEvent.Reconnecting -> error("Unexpected reconnect")
                    is FfiStreamReset -> {
                        engine.onStreamReset()
                        configured = false
                        check(item.codec == FfiCodec.H264 && item.chroma == FfiChroma.YUV420)
                        negotiated = true
                    }
                    is FfiVideoConfig -> {
                        check(item.codec == FfiCodec.H264 && item.chroma == FfiChroma.YUV420 && !item.intraRefresh)
                        check(item.encapsulation == FfiEncapsulation.ANNEX_B)
                        engine.onVideoConfig(item)
                        val csd = codecs.last().csd
                        check(csd.size == 2 && csd.all { it.copyOf(4).contentEquals(byteArrayOf(0, 0, 0, 1)) })
                        configured = true
                    }
                    is FfiEncodedFrame -> {
                        if (frames == 30 && !configured && !item.isKeyframe) continue
                        check(configured)
                        if (frames == 0 || frames == 30) {
                            val info = analyzeAnnexb(item.codec, item.payload)
                            check(item.isKeyframe && info.isKeyframe && info.nalTypes.contains(5.toByte()))
                        }
                        engine.onFrame(item)
                        frames++
                        if (frames == 30) {
                            check(client.sendKey(checkNotNull(webCodeToHidScancode("KeyA")), true))
                            check(client.sendMouseMove(.5f, .5f))
                            check(client.sendMouseButton(FfiMouseButton.LEFT, true, null, null))
                            check(client.sendMouseWheel(0, 1))
                            check(client.enterBackground())
                            Thread.sleep(200)
                            consumer.discardVideo()
                            configured = false
                            check(client.enterForeground())
                        }
                    }
                }
            }
            check(connected && negotiated && codecs.sumOf { it.flags.size } == frames)
            check(codecs.first().flags.first() == 1)
            println("H264 YUV420 Annex-B CSD0/1 IDR frames=$frames tofu=${cfg.tofu} key/mouse pause/resume PASS")
        } finally {
            try { shutdown(client) } finally { engine.close() }
        }
    }
}
