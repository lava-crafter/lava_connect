// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DisplayGeometryTest {
    @Test
    fun pictureIsLetterboxedNotStretched() {
        // Same shape: fills the window.
        assertEquals(2560 to 1600, DisplayGeometry.fitInside(1728, 1080, 2560, 1600))
        // A landscape stream in a portrait window keeps its shape, centred with bars.
        assertEquals(1600 to 1000, DisplayGeometry.fitInside(2560, 1600, 1600, 2560))
        // A portrait stream in a landscape window.
        assertEquals(1000 to 1600, DisplayGeometry.fitInside(1600, 2560, 2560, 1600))
        // Nothing to fit yet: the whole window.
        assertEquals(1080 to 2400, DisplayGeometry.fitInside(0, 0, 1080, 2400))
    }

    @Test
    fun onlyAChangedShapeNeedsANewStream() {
        // The stream matches the window, allowing for decoder-limit rounding.
        assertFalse(DisplayGeometry.needsNewStream(2560, 1600, 2560, 1600))
        assertFalse(DisplayGeometry.needsNewStream(2560, 1600, 1728, 1080))
        assertFalse(DisplayGeometry.needsNewStream(2400, 1080, 1918, 862))
        // Rotated.
        assertTrue(DisplayGeometry.needsNewStream(1600, 2560, 2560, 1600))
        assertTrue(DisplayGeometry.needsNewStream(1080, 2400, 2400, 1080))
        // Split screen: same orientation, different shape.
        assertTrue(DisplayGeometry.needsNewStream(2560, 800, 2560, 1600))
        // Not laid out yet.
        assertFalse(DisplayGeometry.needsNewStream(0, 0, 2560, 1600))
    }
}
