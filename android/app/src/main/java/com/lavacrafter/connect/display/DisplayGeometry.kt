// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import kotlin.math.abs
import kotlin.math.roundToInt

/** Pure size arithmetic for the second screen, kept free of Android classes for unit tests. */
object DisplayGeometry {
    /**
     * The stream size is the requested window size scaled down to the decoder's limits with
     * even rounding, so its aspect ratio can be off by a few pixels; anything beyond this is a
     * window of a different shape (rotated, split screen, resized).
     */
    private const val ASPECT_TOLERANCE = 0.03

    /** The largest `content`-shaped rectangle that fits in `box`, so the picture is never stretched. */
    fun fitInside(
        contentWidth: Int,
        contentHeight: Int,
        boxWidth: Int,
        boxHeight: Int,
    ): Pair<Int, Int> {
        if (contentWidth <= 0 || contentHeight <= 0 || boxWidth <= 0 || boxHeight <= 0) return boxWidth to boxHeight
        val scale = minOf(boxWidth.toDouble() / contentWidth, boxHeight.toDouble() / contentHeight)
        return (contentWidth * scale).roundToInt().coerceIn(1, boxWidth) to
            (contentHeight * scale).roundToInt().coerceIn(1, boxHeight)
    }

    /** Whether a window of this size needs a new stream because its shape differs from the stream's. */
    fun needsNewStream(
        windowWidth: Int,
        windowHeight: Int,
        streamWidth: Int,
        streamHeight: Int,
    ): Boolean {
        if (windowWidth <= 0 || windowHeight <= 0 || streamWidth <= 0 || streamHeight <= 0) return false
        val window = windowWidth.toDouble() / windowHeight
        val stream = streamWidth.toDouble() / streamHeight
        return abs(window - stream) / stream > ASPECT_TOLERANCE
    }
}
