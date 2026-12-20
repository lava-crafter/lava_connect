// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.link

import android.Manifest
import android.annotation.SuppressLint
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.net.wifi.WifiManager
import android.net.wifi.p2p.WifiP2pConfig
import android.net.wifi.p2p.WifiP2pGroup
import android.net.wifi.p2p.WifiP2pInfo
import android.net.wifi.p2p.WifiP2pManager
import android.os.Build
import android.os.Looper
import androidx.annotation.RequiresApi
import androidx.core.content.ContextCompat
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import org.json.JSONObject
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

/**
 * Creates or joins the Wi-Fi Direct group the core asks for (docs/wifi-direct.md) and reports
 * back with `link_prepared`, `link_joined` or `link_failed`. Android has one group at a time,
 * so there is at most one link. Runs on the main thread, like WifiP2pManager's callbacks.
 */
class WifiDirectLink(
    private val context: Context,
    private val scope: CoroutineScope,
    private val command: (JSONObject) -> Unit,
) {
    companion object {
        /** Bits passed to the core: can create a group / can join one. */
        const val HOST = 1
        const val JOIN = 2

        /** `WifiP2pConfig.Builder` (network name and passphrase) needs Android 10. */
        fun support(context: Context): Int =
            if (Build.VERSION.SDK_INT >= 29 &&
                context.packageManager.hasSystemFeature(PackageManager.FEATURE_WIFI_DIRECT)
            ) {
                HOST or JOIN
            } else {
                0
            }

        /**
         * Runtime permissions Wi-Fi Direct needs on this Android version. Before Android 13 it
         * needs fine location, which Android only grants together with coarse location.
         */
        fun permissions(sdk: Int = Build.VERSION.SDK_INT): List<String> =
            if (sdk >= 33) {
                listOf("android.permission.NEARBY_WIFI_DEVICES")
            } else {
                listOf(Manifest.permission.ACCESS_FINE_LOCATION, Manifest.permission.ACCESS_COARSE_LOCATION)
            }

        fun missingPermissions(context: Context): List<String> =
            permissions().filter { context.checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }

        /**
         * Frequency for a new group. On the station's channel the radio does not have to switch
         * between two channels, which would add latency to the second screen; 0 lets Android pick.
         */
        fun groupFrequency(stationMhz: Int): Int = if (stationMhz in 2400..7125) stationMhz else 0

        fun failure(reason: Int): String =
            when (reason) {
                WifiP2pManager.P2P_UNSUPPORTED -> "Wi-Fi Direct is not supported"
                WifiP2pManager.BUSY -> "Wi-Fi Direct is busy"
                else -> "Wi-Fi Direct error $reason"
            }
    }

    private class Active(
        val linkId: String,
        val host: Boolean,
        var job: Job? = null,
        /** The group is up and reported to the core; losing it now is a link failure. */
        var up: Boolean = false,
    )

    private val manager: WifiP2pManager? = context.getSystemService(WifiP2pManager::class.java)
    private var channel: WifiP2pManager.Channel? = null
    private var active: Active? = null
    private var registered = false

    private val receiver =
        object : BroadcastReceiver() {
            override fun onReceive(
                context: Context,
                intent: Intent,
            ) {
                val link = active?.takeIf { it.up } ?: return
                val lost =
                    when (intent.action) {
                        WifiP2pManager.WIFI_P2P_STATE_CHANGED_ACTION -> {
                            intent.getIntExtra(WifiP2pManager.EXTRA_WIFI_STATE, 0) != WifiP2pManager.WIFI_P2P_STATE_ENABLED
                        }

                        WifiP2pManager.WIFI_P2P_CONNECTION_CHANGED_ACTION -> {
                            @Suppress("DEPRECATION")
                            val info = intent.getParcelableExtra<WifiP2pInfo>(WifiP2pManager.EXTRA_WIFI_P2P_INFO)
                            info?.groupFormed == false
                        }

                        else -> {
                            false
                        }
                    }
                if (lost) fail(link, "Wi-Fi Direct group ended")
            }
        }

    /** Handles a `link_requested` event. */
    fun request(event: JSONObject) {
        val linkId = event.getString("link_id")
        val host = event.getString("role") == "host"
        if (active != null) {
            report(linkId, "another Wi-Fi Direct link is in use")
            return
        }
        if (Build.VERSION.SDK_INT < 29 || manager == null) {
            report(linkId, "Wi-Fi Direct needs Android 10")
            return
        }
        if (missingPermissions(context).isNotEmpty()) {
            report(linkId, "Wi-Fi Direct permission is missing; turn Wi-Fi Direct off and on in Lava Connect")
            return
        }
        listen()
        val link = Active(linkId, host)
        active = link
        val ssid = event.getString("ssid")
        val passphrase = event.getString("passphrase")
        val frequency = event.optInt("frequency_mhz")
        link.job =
            scope.launch {
                try {
                    if (host) {
                        val (address, mhz) = createGroup(ssid, passphrase)
                        if (active !== link) return@launch
                        link.up = true
                        command(
                            JSONObject()
                                .put("type", "link_prepared")
                                .put("link_id", linkId)
                                .put("address", address)
                                .put("frequency_mhz", mhz),
                        )
                    } else {
                        joinGroup(ssid, passphrase, frequency)
                        if (active !== link) return@launch
                        link.up = true
                        command(JSONObject().put("type", "link_joined").put("link_id", linkId))
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    if (active === link) fail(link, e.message ?: "Wi-Fi Direct failed")
                }
            }
    }

    /** Handles a `link_released` event: remove or leave the group. */
    fun release(linkId: String) {
        val link = active?.takeIf { it.linkId == linkId } ?: return
        active = null
        link.job?.cancel()
        removeGroup()
    }

    /** The connection service stops: drop any group. */
    fun close() {
        active?.let { release(it.linkId) }
        if (registered) {
            runCatching { context.unregisterReceiver(receiver) }
            registered = false
        }
        // Channels exist only on Android 10+ (see request); close() is API 27.
        if (Build.VERSION.SDK_INT >= 27) channel?.close()
        channel = null
    }

    private fun fail(
        link: Active,
        reason: String,
    ) {
        if (active !== link) return
        active = null
        link.job?.cancel()
        removeGroup()
        report(link.linkId, reason)
    }

    private fun report(
        linkId: String,
        reason: String,
    ) = command(JSONObject().put("type", "link_failed").put("link_id", linkId).put("reason", reason))

    private fun listen() {
        if (registered) return
        val filter =
            IntentFilter().apply {
                addAction(WifiP2pManager.WIFI_P2P_STATE_CHANGED_ACTION)
                addAction(WifiP2pManager.WIFI_P2P_CONNECTION_CHANGED_ACTION)
            }
        ContextCompat.registerReceiver(context, receiver, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
        registered = true
    }

    private fun channel(): WifiP2pManager.Channel =
        channel ?: checkNotNull(manager)
            .initialize(context, Looper.getMainLooper()) {
                channel = null
                active?.let { fail(it, "Wi-Fi Direct service stopped") }
            }.also { channel = it }

    @SuppressLint("MissingPermission")
    private fun removeGroup() {
        val manager = manager ?: return
        val channel = channel ?: return
        runCatching { manager.cancelConnect(channel, null) }
        runCatching { manager.removeGroup(channel, null) }
    }

    @RequiresApi(29)
    private fun config(
        ssid: String,
        passphrase: String,
        frequency: Int,
    ): WifiP2pConfig =
        WifiP2pConfig
            .Builder()
            .setNetworkName(ssid)
            .setPassphrase(passphrase)
            .enablePersistentMode(false)
            .apply {
                if (frequency > 0) setGroupOperatingFrequency(frequency) else setGroupOperatingBand(WifiP2pConfig.GROUP_OWNER_BAND_AUTO)
            }.build()

    /** Creates the group and waits until it has an address; returns it and the frequency. */
    @RequiresApi(29)
    @SuppressLint("MissingPermission")
    private suspend fun createGroup(
        ssid: String,
        passphrase: String,
    ): Pair<String, Int> {
        val manager = checkNotNull(manager)
        val channel = channel()
        // A group left behind (e.g. by a crash) would make createGroup fail as busy.
        runCatching { action { manager.removeGroup(channel, it) } }
        val preferred = groupFrequency(stationFrequency())
        try {
            action { manager.createGroup(channel, config(ssid, passphrase, preferred), it) }
        } catch (e: IllegalStateException) {
            // Some devices refuse a fixed channel; let Android choose.
            if (preferred == 0) throw e
            action { manager.createGroup(channel, config(ssid, passphrase, 0), it) }
        }
        repeat(80) {
            val info = connectionInfo(manager, channel)
            val address = info?.groupOwnerAddress?.hostAddress
            if (info?.groupFormed == true && info.isGroupOwner && address != null) {
                return address to (groupInfo(manager, channel)?.frequency ?: 0)
            }
            delay(250)
        }
        error("the Wi-Fi Direct group did not come up")
    }

    @RequiresApi(29)
    @SuppressLint("MissingPermission")
    private suspend fun joinGroup(
        ssid: String,
        passphrase: String,
        frequency: Int,
    ) {
        val manager = checkNotNull(manager)
        val channel = channel()
        action { manager.connect(channel, config(ssid, passphrase, frequency), it) }
        repeat(80) {
            val info = connectionInfo(manager, channel)
            if (info?.groupFormed == true && !info.isGroupOwner) return
            delay(250)
        }
        error("could not join the Wi-Fi Direct group")
    }

    @Suppress("DEPRECATION")
    private fun stationFrequency(): Int =
        runCatching {
            context.getSystemService(WifiManager::class.java)?.connectionInfo?.frequency ?: 0
        }.getOrDefault(0)

    private suspend fun action(call: (WifiP2pManager.ActionListener) -> Unit) =
        suspendCancellableCoroutine { continuation ->
            call(
                object : WifiP2pManager.ActionListener {
                    override fun onSuccess() {
                        if (continuation.isActive) continuation.resume(Unit)
                    }

                    override fun onFailure(reason: Int) {
                        if (continuation.isActive) continuation.resumeWithException(IllegalStateException(failure(reason)))
                    }
                },
            )
        }

    private suspend fun connectionInfo(
        manager: WifiP2pManager,
        channel: WifiP2pManager.Channel,
    ): WifiP2pInfo? =
        suspendCancellableCoroutine { continuation ->
            manager.requestConnectionInfo(channel) { if (continuation.isActive) continuation.resume(it) }
        }

    @SuppressLint("MissingPermission")
    private suspend fun groupInfo(
        manager: WifiP2pManager,
        channel: WifiP2pManager.Channel,
    ): WifiP2pGroup? =
        suspendCancellableCoroutine { continuation ->
            manager.requestGroupInfo(channel) { if (continuation.isActive) continuation.resume(it) }
        }
}
