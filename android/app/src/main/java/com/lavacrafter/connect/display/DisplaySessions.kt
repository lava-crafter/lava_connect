// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import com.lavacrafter.connect.nativecore.NativeCore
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

    /** A request is in flight; `replacing` is the session it supersedes until the core ends it. */
    data class Waiting(
        val deviceId: String,
        val replacing: ActiveDisplay? = null,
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

    /**
     * Requests a stream. A session already showing for this device is replaced: the core ends
     * it when it sends the new request, and [stopped] then hands back its handle without ending
     * the screen. The caller must have stopped decoding it.
     */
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
        waitFor(deviceId)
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

    /** The state change of [request], apart from the command so unit tests need no JSON. */
    internal fun waitFor(deviceId: String) {
        val replacing = (mutableStatus.value as? DisplayStatus.Active)?.display?.takeIf { it.deviceId == deviceId }
        mutableStatus.value = DisplayStatus.Waiting(deviceId, replacing)
    }

    /** Ends the session from this side (the Activity closed). */
    fun stop(deviceId: String) {
        runCatching { commands?.invoke(JSONObject().put("type", "stop_display").put("device_id", deviceId)) }
        val native =
            when (val current = mutableStatus.value) {
                is DisplayStatus.Active -> current.display.takeIf { it.deviceId == deviceId }?.native
                is DisplayStatus.Waiting -> current.replacing?.takeIf { it.deviceId == deviceId }?.native
                else -> null
            }
        native?.let { NativeCore.displayClose(it) }
        mutableStatus.value = DisplayStatus.Idle
    }

    /**
     * A stream opened. It is shown only if this device is waiting for it; returns the native
     * handles the caller must close: the new one if nobody asked for it (closing ends that
     * session), and a replaced session's that is still open.
     */
    fun started(display: ActiveDisplay): List<Long> {
        val current = mutableStatus.value
        if (current !is DisplayStatus.Waiting || current.deviceId != display.deviceId) return listOf(display.native)
        mutableStatus.value = DisplayStatus.Active(display)
        return listOfNotNull(current.replacing?.native)
    }

    /** The core ended a session; returns the native handle to close if it was active. */
    fun stopped(
        deviceId: String,
        sessionId: String,
        reason: String,
    ): Long? {
        val current = mutableStatus.value
        val replaced = (current as? DisplayStatus.Waiting)?.replacing?.takeIf { it.sessionId == sessionId }
        if (replaced != null) {
            // The session this device's new request replaced; the screen stays open.
            mutableStatus.value = DisplayStatus.Waiting(replaced.deviceId)
            return replaced.native
        }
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
