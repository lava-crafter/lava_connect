// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import java.nio.ByteBuffer
import java.nio.ByteOrder

/** Input kinds; the numbers match `decode_input` in bindings/android-jni. */
enum class InputKind(
    val code: Int,
) {
    TOUCH_DOWN(1),
    TOUCH_MOVE(2),
    TOUCH_UP(3),
    TOUCH_CANCEL(4),
    POINTER_MOVE(5),
    BUTTON_DOWN(6),
    BUTTON_UP(7),
    SCROLL(8),
}

/** One input event; x and y are normalized to the virtual display (0..1). */
data class InputRecord(
    val kind: InputKind,
    val pointerId: Int = 0,
    val x: Float = 0f,
    val y: Float = 0f,
    /** 1 left, 2 right, 3 middle. */
    val button: Int = 0,
    val scrollX: Float = 0f,
    /** Wheel steps; positive scrolls down. */
    val scrollY: Float = 0f,
)

/** A pointer of a MotionEvent, in view pixels. */
data class Pointer(
    val id: Int,
    val x: Float,
    val y: Float,
)

/**
 * Pure mapping from Android input to second-screen records, kept free of Android classes so it
 * can be unit-tested; DisplayActivity extracts the MotionEvent fields.
 */
object DisplayInput {
    const val RECORD_BYTES = 20

    // MotionEvent constants, duplicated so this file does not depend on android.view.
    const val ACTION_DOWN = 0
    const val ACTION_UP = 1
    const val ACTION_MOVE = 2
    const val ACTION_CANCEL = 3
    const val ACTION_POINTER_DOWN = 5
    const val ACTION_POINTER_UP = 6
    const val ACTION_HOVER_MOVE = 7
    const val ACTION_SCROLL = 8
    const val ACTION_BUTTON_PRESS = 11
    const val ACTION_BUTTON_RELEASE = 12
    const val BUTTON_PRIMARY = 1
    const val BUTTON_SECONDARY = 2
    const val BUTTON_TERTIARY = 4

    /** The host accepts 16 touch slots. */
    private const val MAX_TOUCH_ID = 16

    private fun normalize(
        value: Float,
        size: Int,
    ): Float = if (size <= 0) 0f else (value / size).coerceIn(0f, 1f)

    fun touch(
        action: Int,
        actionIndex: Int,
        pointers: List<Pointer>,
        width: Int,
        height: Int,
    ): List<InputRecord> {
        fun record(
            kind: InputKind,
            pointer: Pointer,
        ) = InputRecord(kind, pointer.id % MAX_TOUCH_ID, normalize(pointer.x, width), normalize(pointer.y, height))
        return when (action) {
            ACTION_DOWN, ACTION_POINTER_DOWN -> {
                listOfNotNull(pointers.getOrNull(actionIndex)?.let { record(InputKind.TOUCH_DOWN, it) })
            }

            ACTION_MOVE -> {
                pointers.map { record(InputKind.TOUCH_MOVE, it) }
            }

            ACTION_UP, ACTION_POINTER_UP -> {
                listOfNotNull(pointers.getOrNull(actionIndex)?.let { record(InputKind.TOUCH_UP, it) })
            }

            ACTION_CANCEL -> {
                listOf(InputRecord(InputKind.TOUCH_CANCEL))
            }

            else -> {
                emptyList()
            }
        }
    }

    /**
     * Mouse and touchpad input. `actionButton` is MotionEvent.getActionButton(); `vScroll` and
     * `hScroll` are AXIS_VSCROLL / AXIS_HSCROLL (Android's vertical axis is positive upwards).
     */
    fun mouse(
        action: Int,
        x: Float,
        y: Float,
        width: Int,
        height: Int,
        actionButton: Int = 0,
        vScroll: Float = 0f,
        hScroll: Float = 0f,
    ): List<InputRecord> {
        val nx = normalize(x, width)
        val ny = normalize(y, height)
        val button =
            when (actionButton) {
                BUTTON_PRIMARY -> 1
                BUTTON_SECONDARY -> 2
                BUTTON_TERTIARY -> 3
                else -> 0
            }
        return when (action) {
            ACTION_HOVER_MOVE, ACTION_MOVE -> {
                listOf(InputRecord(InputKind.POINTER_MOVE, x = nx, y = ny))
            }

            ACTION_BUTTON_PRESS -> {
                if (button == 0) emptyList() else listOf(InputRecord(InputKind.BUTTON_DOWN, x = nx, y = ny, button = button))
            }

            ACTION_BUTTON_RELEASE -> {
                if (button == 0) emptyList() else listOf(InputRecord(InputKind.BUTTON_UP, x = nx, y = ny, button = button))
            }

            ACTION_SCROLL -> {
                if (vScroll == 0f && hScroll == 0f) {
                    emptyList()
                } else {
                    listOf(InputRecord(InputKind.SCROLL, x = nx, y = ny, scrollX = hScroll, scrollY = -vScroll))
                }
            }

            else -> {
                emptyList()
            }
        }
    }

    /** Little-endian records for NativeCore.displaySendInput. */
    fun encode(records: List<InputRecord>): ByteArray {
        val buffer = ByteBuffer.allocate(records.size * RECORD_BYTES).order(ByteOrder.LITTLE_ENDIAN)
        for (record in records) {
            buffer.put(record.kind.code.toByte())
            buffer.put(record.pointerId.toByte())
            buffer.put(record.button.toByte())
            buffer.put(0)
            buffer.putFloat(record.x)
            buffer.putFloat(record.y)
            buffer.putFloat(record.scrollX.coerceIn(-100f, 100f))
            buffer.putFloat(record.scrollY.coerceIn(-100f, 100f))
        }
        return buffer.array()
    }
}
