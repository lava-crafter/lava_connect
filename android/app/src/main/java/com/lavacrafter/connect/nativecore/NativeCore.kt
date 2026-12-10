// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.nativecore

object NativeCore {
    init {
        System.loadLibrary("lava_connect")
    }

    external fun create(
        storageDir: String,
        name: String,
        storageKey: String,
        port: Int,
        /** `WifiDirectLink.HOST` / `JOIN` bits. */
        wifiDirect: Int,
    ): Long

    external fun stop(handle: Long)

    external fun command(
        handle: Long,
        json: String,
    )

    external fun snapshot(handle: Long): String

    external fun events(handle: Long): String

    external fun greeting(): String

    /** Takes the channel of a started second-screen session; 0 if it is gone. */
    external fun displayOpen(
        handle: Long,
        sessionId: String,
    ): Long

    /**
     * Writes the next frame into the direct [buffer] (9-byte header: pts u64 LE, flags; then
     * Annex-B). Returns its length, 0 on timeout, -1 when the session ended, -2 if it did not fit.
     */
    external fun displayNextFrame(
        display: Long,
        buffer: java.nio.ByteBuffer,
        timeoutMs: Int,
    ): Int

    external fun displaySendInput(
        display: Long,
        records: ByteArray,
    )

    external fun displayRequestKeyframe(display: Long)

    external fun displayClose(display: Long)
}
