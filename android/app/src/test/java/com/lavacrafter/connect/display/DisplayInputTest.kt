// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer
import java.nio.ByteOrder

class DisplayInputTest {
    private val pointers = listOf(Pointer(0, 100f, 50f), Pointer(17, 400f, 300f))

    @Test
    fun touchDownAndUpUseTheActionPointerAndNormalize() {
        val down = DisplayInput.touch(DisplayInput.ACTION_POINTER_DOWN, 1, pointers, 400, 300)
        // Pointer IDs wrap into the host's 16 slots; coordinates stay within 0..1.
        assertEquals(listOf(InputRecord(InputKind.TOUCH_DOWN, 1, 1f, 1f)), down)
        val up = DisplayInput.touch(DisplayInput.ACTION_UP, 0, pointers, 400, 300)
        assertEquals(listOf(InputRecord(InputKind.TOUCH_UP, 0, 0.25f, 50f / 300f)), up)
    }

    @Test
    fun touchMoveSendsEveryPointerAndCancelClearsAll() {
        val move = DisplayInput.touch(DisplayInput.ACTION_MOVE, 0, pointers, 400, 300)
        assertEquals(2, move.size)
        assertTrue(move.all { it.kind == InputKind.TOUCH_MOVE })
        assertEquals(
            listOf(InputRecord(InputKind.TOUCH_CANCEL)),
            DisplayInput.touch(DisplayInput.ACTION_CANCEL, 0, pointers, 400, 300),
        )
        assertTrue(DisplayInput.touch(DisplayInput.ACTION_MOVE, 0, pointers, 0, 0).all { it.x == 0f && it.y == 0f })
    }

    @Test
    fun mouseButtonsAndScroll() {
        assertEquals(
            listOf(InputRecord(InputKind.BUTTON_DOWN, x = 0.5f, y = 0.5f, button = 2)),
            DisplayInput.mouse(DisplayInput.ACTION_BUTTON_PRESS, 200f, 150f, 400, 300, DisplayInput.BUTTON_SECONDARY),
        )
        // Android's vertical scroll axis is positive upwards; the host expects positive = down.
        val scroll = DisplayInput.mouse(DisplayInput.ACTION_SCROLL, 0f, 0f, 400, 300, vScroll = 1f)
        assertEquals(-1f, scroll.single().scrollY)
        assertTrue(DisplayInput.mouse(DisplayInput.ACTION_BUTTON_PRESS, 0f, 0f, 400, 300, 0).isEmpty())
        assertEquals(InputKind.POINTER_MOVE, DisplayInput.mouse(DisplayInput.ACTION_HOVER_MOVE, 1f, 1f, 4, 3).single().kind)
    }

    @Test
    fun encodingMatchesTheNativeLayout() {
        val bytes = DisplayInput.encode(listOf(InputRecord(InputKind.SCROLL, 3, 0.5f, 0.25f, 1, 0f, 500f)))
        assertEquals(DisplayInput.RECORD_BYTES, bytes.size)
        val buffer = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN)
        assertEquals(8, buffer.get(0).toInt())
        assertEquals(3, buffer.get(1).toInt())
        assertEquals(1, buffer.get(2).toInt())
        assertEquals(0.5f, buffer.getFloat(4))
        assertEquals(0.25f, buffer.getFloat(8))
        // Clamped to the host's limit.
        assertEquals(100f, buffer.getFloat(16))
    }
}
