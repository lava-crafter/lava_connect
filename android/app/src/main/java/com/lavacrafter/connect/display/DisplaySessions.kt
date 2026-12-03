// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONObject

/** A second-screen session whose stream is open. `native` is the JNI display handle. */
data class ActiveDisplay(
    val deviceId: String,
    val sessionId: String,
    val width: Int,
    val height: Int,
    val refreshHz: Int,
    val native: Long,
)

sealed interface DisplayStatus {
    data object Idle : DisplayStatus

    data class Waiting(
        val deviceId: String,
    ) : DisplayStatus

    data class Active(
        val display: ActiveDisplay,
    ) : DisplayStatus

    data class Stopped(
        val deviceId: String,
        val reason: String,
    ) : DisplayStatus
}

/**
 * Shared between ConnectService (which owns the core and receives its events) and
 * DisplayActivity (which shows the stream). Both live in the app process.
 */
object DisplaySessions {
    private val mutableStatus = MutableStateFlow<DisplayStatus>(DisplayStatus.Idle)
    val status: StateFlow<DisplayStatus> = mutableStatus.asStateFlow()

    /** Sends a core command; set by ConnectService while its core runs. */
    @Volatile var commands: ((JSONObject) -> Unit)? = null

    fun request(
        deviceId: String,
        width: Int,
        height: Int,
        densityDpi: Int,
        refreshHz: Int,
        maxWidth: Int,
        maxHeight: Int,
        maxRefreshHz: Int,
    ) {
        val send = commands ?: error("Connection service is not running")
        mutableStatus.value = DisplayStatus.Waiting(deviceId)
        send(
            JSONObject()
                .put("type", "request_display")
                .put("device_id", deviceId)
                .put("width", width)
                .put("height", height)
                .put("density_dpi", densityDpi)
                .put("refresh_hz", refreshHz)
                .put("max_width", maxWidth)
                .put("max_height", maxHeight)
                .put("max_refresh_hz", maxRefreshHz),
        )
    }

    /** Ends the session from this side (the Activity closed). */
    fun stop(deviceId: String) {
        runCatching { commands?.invoke(JSONObject().put("type", "stop_display").put("device_id", deviceId)) }
        val current = mutableStatus.value
        if (current is DisplayStatus.Active && current.display.deviceId == deviceId) {
            com.lavacrafter.connect.nativecore.NativeCore
                .displayClose(current.display.native)
        }
        mutableStatus.value = DisplayStatus.Idle
    }

    fun started(display: ActiveDisplay) {
        mutableStatus.value = DisplayStatus.Active(display)
    }

    /** The core ended a session; returns the native handle to close if it was active. */
    fun stopped(
        deviceId: String,
        sessionId: String,
        reason: String,
    ): Long? {
        val current = mutableStatus.value
        val native = (current as? DisplayStatus.Active)?.display?.takeIf { it.sessionId == sessionId }?.native
        val ours =
            when (current) {
                is DisplayStatus.Active -> current.display.sessionId == sessionId
                is DisplayStatus.Waiting -> current.deviceId == deviceId
                else -> false
            }
        if (ours) mutableStatus.value = DisplayStatus.Stopped(deviceId, reason)
        return native
    }

    fun reset() {
        mutableStatus.value = DisplayStatus.Idle
    }
}
