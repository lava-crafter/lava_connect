// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Before
import org.junit.Test

class DisplaySessionsTest {
    private fun display(
        deviceId: String,
        sessionId: String,
        native: Long,
    ) = ActiveDisplay(deviceId, sessionId, 1920, 1200, 60, native)

    private fun request(deviceId: String) = DisplaySessions.waitFor(deviceId)

    @Before
    fun setUp() {
        DisplaySessions.reset()
    }

    @After
    fun tearDown() {
        DisplaySessions.reset()
    }

    @Test
    fun aStreamNobodyWaitsForIsHandedBackToClose() {
        // Idle: nobody asked.
        assertEquals(listOf(7L), DisplaySessions.started(display("host-a", "s1", 7)))
        assertEquals(DisplayStatus.Idle, DisplaySessions.status.value)
        // Waiting for another device.
        request("host-a")
        assertEquals(listOf(8L), DisplaySessions.started(display("host-b", "s2", 8)))
        assertEquals(DisplayStatus.Waiting("host-a"), DisplaySessions.status.value)
        // Active already: a second stream does not replace the one on screen.
        val shown = display("host-a", "s3", 9)
        assertEquals(emptyList<Long>(), DisplaySessions.started(shown))
        assertEquals(listOf(10L), DisplaySessions.started(display("host-a", "s4", 10)))
        assertEquals(DisplayStatus.Active(shown), DisplaySessions.status.value)
    }

    @Test
    fun aReplacedSessionEndsQuietlyAndItsHandleIsClosedOnce() {
        request("host-a")
        val first = display("host-a", "s1", 1)
        DisplaySessions.started(first)
        // The window rotated: ask again while the first stream is still open.
        request("host-a")
        assertEquals(DisplayStatus.Waiting("host-a", first), DisplaySessions.status.value)
        // The core ends the replaced session: close its handle, keep the screen.
        assertEquals(1L, DisplaySessions.stopped("host-a", "s1", "replaced by a new request"))
        assertEquals(DisplayStatus.Waiting("host-a"), DisplaySessions.status.value)
        val second = display("host-a", "s2", 2)
        assertEquals(emptyList<Long>(), DisplaySessions.started(second))
        assertEquals(DisplayStatus.Active(second), DisplaySessions.status.value)
    }

    @Test
    fun aNewStreamBeforeTheReplacedOneEndsClosesBoth() {
        request("host-a")
        val first = display("host-a", "s1", 1)
        DisplaySessions.started(first)
        request("host-a")
        val second = display("host-a", "s2", 2)
        assertEquals(listOf(1L), DisplaySessions.started(second))
        // Its stop arriving later is not about the screen being shown.
        assertNull(DisplaySessions.stopped("host-a", "s1", "replaced by a new request"))
        assertEquals(DisplayStatus.Active(second), DisplaySessions.status.value)
    }

    @Test
    fun theHostEndingTheSessionStopsTheScreen() {
        request("host-a")
        DisplaySessions.started(display("host-a", "s1", 1))
        assertEquals(1L, DisplaySessions.stopped("host-a", "s1", "encoder failed"))
        assertEquals(DisplayStatus.Stopped("host-a", "encoder failed"), DisplaySessions.status.value)
    }
}
