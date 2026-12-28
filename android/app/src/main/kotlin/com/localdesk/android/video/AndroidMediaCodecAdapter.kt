package com.localdesk.android.video

import android.media.MediaCodec
import android.media.MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency
import android.media.MediaFormat
import android.os.Build
import android.view.Surface
import java.nio.ByteBuffer
import uniffi.localdesk_ffi.*

class AndroidOutputSurface(val surface: Surface) : OutputSurface {
    override fun valid() = surface.isValid
}

class AndroidMediaCodecAdapter : HardwareDecoderAdapter {
    private var decoder: MediaCodec? = null
    private val codec get() = checkNotNull(decoder)
    private val info = MediaCodec.BufferInfo()

    override fun configure(config: FfiVideoConfig, surface: OutputSurface) {
        val mime = when (config.codec) {
            FfiCodec.H264 -> MediaFormat.MIMETYPE_VIDEO_AVC
            FfiCodec.HEVC -> MediaFormat.MIMETYPE_VIDEO_HEVC
        }
        decoder = MediaCodec.createDecoderByType(mime)
        val format = MediaFormat.createVideoFormat(mime, config.width.toInt(), config.height.toInt())
        codecSpecificData(config).forEachIndexed { i, bytes -> format.setByteBuffer("csd-$i", ByteBuffer.wrap(bytes)) }
        format.setInteger(MediaFormat.KEY_PRIORITY, 0)
        if (Build.VERSION.SDK_INT >= 30 &&
            codec.codecInfo.getCapabilitiesForType(mime).isFeatureSupported(FEATURE_LowLatency)) {
            format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
        }
        codec.configure(format, (surface as AndroidOutputSurface).surface, null, 0)
        codec.start()
    }

    override fun dequeueInputBuffer(timeoutUs: Long) = codec.dequeueInputBuffer(timeoutUs)

    override fun queueInputBuffer(index: Int, data: ByteArray, ptsUs: Long, flags: Int) {
        val buffer = checkNotNull(codec.getInputBuffer(index))
        check(data.size <= buffer.capacity())
        buffer.clear()
        buffer.put(data)
        codec.queueInputBuffer(index, 0, data.size, ptsUs, flags)
    }

    override fun dequeueOutputBuffer(timeoutUs: Long) = codec.dequeueOutputBuffer(info, timeoutUs)
    override fun releaseOutputBuffer(index: Int, render: Boolean) = codec.releaseOutputBuffer(index, render)

    override fun stopAndRelease() {
        val old = decoder ?: return
        decoder = null
        try {
            old.stop()
        } catch (_: IllegalStateException) {
            // A failed configuration never reached Started.
        } finally {
            old.release()
        }
    }
}
