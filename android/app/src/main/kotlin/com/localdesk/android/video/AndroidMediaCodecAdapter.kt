package com.localdesk.android.video

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.view.Surface
import java.nio.ByteBuffer
import uniffi.localdesk_ffi.*

class AndroidOutputSurface(val surface: Surface) : OutputSurface { override fun valid() = surface.isValid }
data class DecoderCandidate(
    val name: String,
    val mime: String,
    val hardwareAccelerated: Boolean,
    val lowLatency: Boolean,
    val softwareOnly: Boolean,
)

fun selectPreferredDecoderName(codecs: List<DecoderCandidate>, mime: String): String? =
    codecs.filter { it.mime.equals(mime, true) && !it.softwareOnly && it.name.isNotBlank() }
        .maxByOrNull {
            when {
                it.hardwareAccelerated && it.lowLatency -> 2
                it.hardwareAccelerated -> 1
                else -> 0
            }
        }?.name

class AndroidMediaCodecAdapter : HardwareDecoderAdapter {
    private var decoder: MediaCodec? = null
    private val codec get() = checkNotNull(decoder)
    private val info = MediaCodec.BufferInfo()

    private fun lowLatency(info: MediaCodecInfo, mime: String) =
        Build.VERSION.SDK_INT >= 30 && info.getCapabilitiesForType(mime)
            .isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)

    override fun configure(config: FfiVideoConfig, surface: OutputSurface) {
        val mime = when (config.codec) {
            FfiCodec.H264 -> MediaFormat.MIMETYPE_VIDEO_AVC
            FfiCodec.HEVC -> MediaFormat.MIMETYPE_VIDEO_HEVC
        }
        val candidates = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.mapNotNull { info ->
            if (info.isEncoder || info.supportedTypes.none { it.equals(mime, true) }) return@mapNotNull null
            DecoderCandidate(info.name, mime, Build.VERSION.SDK_INT >= 29 && info.isHardwareAccelerated,
                runCatching { lowLatency(info, mime) }.getOrDefault(false),
                Build.VERSION.SDK_INT >= 29 && info.isSoftwareOnly)
        }
        val preferred = selectPreferredDecoderName(candidates, mime)
        val width = config.width.toInt()
        val height = config.height.toInt()
        val csd = codecSpecificData(config)
        val output = (surface as AndroidOutputSurface).surface

        fun create(name: String?, boost: Boolean): MediaCodec {
            val selected = if (name == null) MediaCodec.createDecoderByType(mime) else MediaCodec.createByCodecName(name)
            try {
                val format = MediaFormat.createVideoFormat(mime, width, height)
                csd.forEachIndexed { i, bytes -> format.setByteBuffer("csd-$i", ByteBuffer.wrap(bytes)) }
                format.setInteger(MediaFormat.KEY_PRIORITY, 0)
                format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, maxOf(width * height, 2 * 1024 * 1024))
                if (Build.VERSION.SDK_INT >= 30 && lowLatency(selected.codecInfo, mime)) {
                    format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                }
                if (boost) format.setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
                selected.configure(format, output, null, 0)
                selected.setVideoScalingMode(MediaCodec.VIDEO_SCALING_MODE_SCALE_TO_FIT)
                selected.start()
                return selected
            } catch (failure: Exception) {
                selected.release()
                throw failure
            }
        }
        decoder = try {
            create(preferred, true)
        } catch (_: Exception) {
            try {
                create(preferred, false)
            } catch (failure: Exception) {
                if (preferred == null) throw failure
                create(null, false)
            }
        }
    }

    override fun dequeueInputBuffer(timeoutUs: Long) = codec.dequeueInputBuffer(timeoutUs)
    override fun queueInputBuffer(index: Int, data: ByteArray, ptsUs: Long, flags: Int) {
        val buffer = checkNotNull(codec.getInputBuffer(index))
        check(data.size <= buffer.capacity())
        buffer.clear()
        buffer.put(data)
        codec.queueInputBuffer(index, 0, data.size, ptsUs, flags)
    }
    override fun dequeueOutputBuffer(timeoutUs: Long): DequeuedOutput? {
        val index = codec.dequeueOutputBuffer(info, timeoutUs)
        return if (index >= 0) DequeuedOutput(index, info.presentationTimeUs) else null
    }
    override fun releaseOutputBuffer(index: Int, render: Boolean) {
        if (render) codec.releaseOutputBuffer(index, System.nanoTime()) else codec.releaseOutputBuffer(index, false)
    }
    override fun stopAndRelease() {
        val old = decoder ?: return
        decoder = null
        try { old.stop() } catch (_: IllegalStateException) { } finally { old.release() }
    }
}
