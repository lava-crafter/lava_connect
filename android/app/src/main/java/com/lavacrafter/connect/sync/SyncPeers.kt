// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.sync

import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.os.RemoteException
import com.lavacrafter.connect.DeviceInfo
import com.lavacrafter.plugin.sync.ISyncEvents
import com.lavacrafter.plugin.sync.SyncPeer

/** A trusted device as Lava Note sees it (`SyncPeer`, which has no equality of its own). */
internal data class PeerState(
    val id: String,
    val name: String,
    val online: Boolean,
    val allowed: Boolean,
    val ready: Boolean,
) {
    fun offline() = copy(online = false, ready = false)

    fun toPeer() =
        SyncPeer().also {
            it.deviceId = id
            it.name = name
            it.online = online
            it.allowed = allowed
            it.ready = ready
        }
}

internal fun DeviceInfo.toPeerState() =
    PeerState(
        id = id,
        name = name,
        online = state == "connected",
        allowed = dataSyncEnabled,
        ready = dataSyncReady,
    )

/**
 * The devices Lava Note can sync with, shared between ConnectService (which owns the core) and
 * [SyncTransportService] (which Lava Note binds). Both live in the app process.
 *
 * Lava Note forgets a device it is told was removed, so that is only said when a running core no
 * longer trusts the device; while no core runs every device is just offline.
 */
internal class SyncPeers {
    companion object {
        val shared = SyncPeers()
    }

    private val lock = Any()
    private var localId: String? = null
    private var peers = emptyMap<String, PeerState>()
    private var listener: ISyncEvents? = null
    private var listenerDeath: IBinder.DeathRecipient? = null

    /** Opens a channel to a device, or returns null; set while the core runs. */
    @Volatile private var opener: ((String) -> ParcelFileDescriptor?)? = null

    fun coreStarted(open: (String) -> ParcelFileDescriptor?) {
        opener = open
    }

    fun coreStopped() {
        opener = null
        synchronized(lock) { publish(peers.mapValues { it.value.offline() }) }
    }

    /** Applies a snapshot. A core that failed keeps its last one, with devices still connected. */
    fun update(
        localId: String,
        running: Boolean,
        devices: List<DeviceInfo>,
    ) = synchronized(lock) {
        this.localId = localId
        if (running) {
            publish(devices.filter { it.trusted }.map { it.toPeerState() }.associateBy { it.id })
        } else {
            publish(peers.mapValues { it.value.offline() })
        }
    }

    /** Throws until the core has run in this process: Lava Note then tries again later. */
    fun localDeviceId(): String = synchronized(lock) { localId } ?: error("Lava Connect is not running")

    fun peers(): Array<SyncPeer> = synchronized(lock) { peers.values.map { it.toPeer() } }.toTypedArray()

    /** Our end of a new channel, which the caller owns. */
    fun open(deviceId: String): ParcelFileDescriptor? {
        val open = opener ?: return null
        // The core may stop at any moment, which makes its handle invalid.
        return runCatching { open(deviceId) }.getOrNull()
    }

    /** Lava Note is the only client, so the listener set last is the only one. */
    fun setListener(next: ISyncEvents?) {
        synchronized(lock) {
            dropListener()
            if (next == null) return
            val death = IBinder.DeathRecipient { synchronized(lock) { if (listener === next) dropListener() } }
            try {
                next.asBinder().linkToDeath(death, 0)
            } catch (_: RemoteException) {
                return // Already dead.
            }
            listener = next
            listenerDeath = death
        }
    }

    private fun dropListener() {
        val death = listenerDeath
        if (death != null) runCatching { listener?.asBinder()?.unlinkToDeath(death, 0) }
        listener = null
        listenerDeath = null
    }

    /** Under the lock, so that events leave in the order of the changes. The calls are oneway. */
    private fun publish(next: Map<String, PeerState>) {
        val previous = peers
        peers = next
        for (peer in next.values) if (previous[peer.id] != peer) tell { it.onPeerChanged(peer.toPeer()) }
        for (id in previous.keys - next.keys) tell { it.onPeerRemoved(id) }
    }

    private fun tell(event: (ISyncEvents) -> Unit) {
        val current = listener ?: return
        try {
            event(current)
        } catch (_: RemoteException) {
            dropListener()
        }
    }
}
