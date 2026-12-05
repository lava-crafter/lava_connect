// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DecoderFailuresTest {
    @Test
    fun givesUpAfterThreeFailuresWithoutARenderedFrame() {
        val failures = DecoderFailures()
        assertFalse(failures.failed())
        assertFalse(failures.failed())
        assertTrue(failures.failed())
    }

    @Test
    fun aRenderedFrameStartsTheCountAgain() {
        val failures = DecoderFailures()
        assertFalse(failures.failed())
        assertFalse(failures.failed())
        failures.rendered()
        assertFalse(failures.failed())
        assertFalse(failures.failed())
        assertTrue(failures.failed())
    }
}
