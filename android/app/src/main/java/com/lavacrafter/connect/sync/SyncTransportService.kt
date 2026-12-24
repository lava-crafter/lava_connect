// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.sync

import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.IBinder
import android.os.ParcelFileDescriptor
import com.lavacrafter.connect.BuildConfig
import com.lavacrafter.plugin.api.ILavaPlugin
import com.lavacrafter.plugin.api.PeerIdentity
import com.lavacrafter.plugin.api.PluginProtocol
import com.lavacrafter.plugin.sync.ISyncEvents
import com.lavacrafter.plugin.sync.ISyncTransport
import com.lavacrafter.plugin.sync.SyncPeer
import com.lavacrafter.plugin.sync.SyncProtocol

/** Lava Note of this build type. */
internal const val LAVA_NOTE_PACKAGE = BuildConfig.LAVA_NOTE_PACKAGE

/**
 * Lava Note binds this to see the devices and open channels to them. It does not start the
 * connection: the user may have stopped it on purpose.
 */
class SyncTransportService : Service() {
    override fun onBind(intent: Intent?): IBinder = SyncTransportPlugin(applicationContext, SyncPeers.shared)
}

/** What [SyncTransportService] serves. Every call checks who is calling. */
internal class SyncTransportPlugin(
    private val context: Context,
    private val peers: SyncPeers,
) : ILavaPlugin.Stub() {
    private val transport =
        object : ISyncTransport.Stub() {
            override fun localDeviceId(): String {
                requireLavaNote()
                return peers.localDeviceId()
            }

            override fun peers(): Array<SyncPeer> {
                requireLavaNote()
                return peers.peers()
            }

            /** Writing the reply closes this process's copy of the descriptor. */
            override fun openChannel(peerId: String?): ParcelFileDescriptor? {
                requireLavaNote()
                if (peerId == null || !SyncProtocol.isValidDeviceId(peerId)) return null
                return peers.open(peerId)
            }

            override fun setListener(listener: ISyncEvents?) {
                requireLavaNote()
                peers.setListener(listener)
            }
        }

    override fun negotiate(
        major: Int,
        minor: Int,
    ): Int {
        requireLavaNote()
        return if (major == PluginProtocol.MAJOR && minor >= 0) PluginProtocol.MINOR else -1
    }

    override fun getCapability(
        capabilityId: String?,
        major: Int,
        minor: Int,
    ): IBinder? {
        requireLavaNote()
        val known = capabilityId == SyncProtocol.CAPABILITY && major == SyncProtocol.MAJOR && minor in 0..SyncProtocol.MINOR
        return if (known) transport.asBinder() else null
    }

    private fun requireLavaNote() = PeerIdentity.requireCaller(context, LAVA_NOTE_PACKAGE)
}
