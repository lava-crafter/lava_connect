// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import com.lavacrafter.connect.nativecore.NativeCore
import java.nio.ByteBuffer
import java.nio.ByteOrder

/** Largest frame accepted from the core (its display-stream limit) plus the 9-byte header. */
private const val FRAME_BUFFER_BYTES = 4 * 1024 * 1024 + 16
private const val HEADER_BYTES = 9
private const val TAG = "LavaDisplay"

/** The largest H.264 size and rate this device decodes, for the display request. */
data class DecoderLimits(
    val maxWidth: Int,
    val maxHeight: Int,
    val maxRefreshHz: Int,
)

fun decoderLimits(
    width: Int,
    height: Int,
): DecoderLimits {
    val codec =
        MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.firstOrNull { info ->
            !info.isEncoder && info.supportedTypes.any { it.equals(MediaFormat.MIMETYPE_VIDEO_AVC, ignoreCase = true) }
        } ?: return DecoderLimits(1920, 1080, 60)
    val video =
        codec.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_AVC).videoCapabilities
            ?: return DecoderLimits(1920, 1080, 60)
    // Fit the screen's aspect ratio inside what the decoder supports.
    var w = width
    var h = height
    while ((w > 2 && h > 2) && !video.isSizeSupported(w, h)) {
        w = (w * 0.9).toInt() and 1.inv()
        h = (h * 0.9).toInt() and 1.inv()
    }
    val rate =
        runCatching {
            video
                .getSupportedFrameRatesFor(w, h)
                .upper
                .toInt()
        }.getOrDefault(60)
    return DecoderLimits(w, h, rate.coerceIn(1, 240))
}

/**
 * Counts decoder failures in a row. Only a rendered frame proves the decoder works: passes
 * that time out or skip frames waiting for a keyframe prove nothing, so they do not reset it.
 */
class DecoderFailures(
    private val limit: Int = 3,
) {
    private var count = 0

    fun rendered() {
        count = 0
    }

    /** Records a failure; true when it is time to give up. */
    fun failed(): Boolean = ++count >= limit
}

/**
 * Pulls frames from the core and renders them to `surface` with as little buffering as
 * MediaCodec allows. Runs until [shutdown] or the session ends; `onEnded` reports why, except
 * after [shutdown].
 */
class DisplayDecoder(
    private val native: Long,
    private val surface: Surface,
    private val width: Int,
    private val height: Int,
    private val onEnded: (String?) -> Unit,
) : Thread("lava-display-decoder") {
    @Volatile private var running = true

    /** Set by [shutdown]: the owner stopped decoding on purpose and needs no `onEnded`. */
    @Volatile private var cancelled = false
    private var lastKeyframeRequest = 0L

    fun shutdown() {
        cancelled = true
        running = false
    }

    private fun requestKeyframe() {
        val now = SystemClock.elapsedRealtime()
        if (now - lastKeyframeRequest > 250) {
            lastKeyframeRequest = now
            NativeCore.displayRequestKeyframe(native)
        }
    }

    private fun createCodec(): MediaCodec {
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height)
        format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, FRAME_BUFFER_BYTES)
        format.setInteger(MediaFormat.KEY_PRIORITY, 0)
        if (Build.VERSION.SDK_INT >= 30) format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
        val codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        // Vendor low-latency switches; decoders ignore keys they do not know.
        if (codec.name.startsWith("c2.qti") || codec.name.startsWith("OMX.qcom")) {
            format.setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
            format.setInteger("vendor.qti-ext-dec-picture-order.enable", 1)
        }
        codec.configure(format, surface, null, 0)
        codec.start()
        return codec
    }

    override fun run() {
        val frame = ByteBuffer.allocateDirect(FRAME_BUFFER_BYTES).order(ByteOrder.LITTLE_ENDIAN)
        val info = MediaCodec.BufferInfo()
        val failures = DecoderFailures()
        var reason: String? = null
        while (running) {
            val codec =
                try {
                    createCodec()
                } catch (e: Exception) {
                    reason = e.message ?: "Video decoder unavailable"
                    break
                }
            var waitingKeyframe = true
            requestKeyframe()
            try {
                while (running) {
                    val length = NativeCore.displayNextFrame(native, frame, 100)
                    if (length == -1) {
                        running = false
                        break
                    }
                    if (length == -2) {
                        waitingKeyframe = true
                        continue
                    }
                    if (length > 0) {
                        val keyframe = (frame.get(8).toInt() and 1) != 0
                        if (waitingKeyframe && !keyframe) {
                            requestKeyframe()
                        } else {
                            val index = codec.dequeueInputBuffer(20_000)
                            val input = if (index >= 0) codec.getInputBuffer(index) else null
                            if (input == null || input.capacity() < length - HEADER_BYTES) {
                                // The decoder is behind; skip ahead to the next keyframe.
                                if (index >= 0) codec.queueInputBuffer(index, 0, 0, 0, 0)
                                waitingKeyframe = true
                                requestKeyframe()
                            } else {
                                waitingKeyframe = false
                                val ptsUs = frame.getLong(0)
                                frame.position(HEADER_BYTES).limit(length)
                                input.clear()
                                input.put(frame)
                                frame.clear()
                                val flags = if (keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                                codec.queueInputBuffer(index, 0, length - HEADER_BYTES, ptsUs, flags)
                            }
                        }
                    }
                    // Render every decoded frame at once: the newest picture is what matters.
                    while (true) {
                        val out = codec.dequeueOutputBuffer(info, 0)
                        if (out < 0) break
                        codec.releaseOutputBuffer(out, true)
                        failures.rendered()
                    }
                }
            } catch (e: Exception) {
                // A corrupt stream or a codec reset: rebuild the decoder from a keyframe.
                Log.w(TAG, "decoder error", e)
                if (failures.failed()) {
                    reason = e.message ?: "Video decoder failed"
                    running = false
                }
            } finally {
                runCatching { codec.stop() }
                runCatching { codec.release() }
            }
        }
        if (!cancelled) onEnded(reason)
    }
}
