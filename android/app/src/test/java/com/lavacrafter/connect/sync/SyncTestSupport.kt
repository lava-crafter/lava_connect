// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.sync

import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInfo
import android.content.pm.Signature
import android.os.Binder
import android.os.IBinder
import android.os.Parcel
import com.lavacrafter.connect.DeviceInfo
import com.lavacrafter.plugin.sync.ISyncEvents
import com.lavacrafter.plugin.sync.SyncPeer
import org.robolectric.Shadows.shadowOf
import org.robolectric.shadows.ShadowBinder

internal const val LOCAL = "10ca1"
internal const val PEER = "aaaa"
internal const val OTHER = "bbbb"

/** A Lava Note that is only a package and a signature, for the checks that ask Android about it. */
internal object FakeLavaNote {
    const val UID = 23_456

    fun install(
        context: Context,
        signedLikeUs: Boolean = true,
    ) {
        val packages = shadowOf(context.packageManager)
        packages.getInternalMutablePackageInfo(context.packageName).sign("01")
        packages.installPackage(
            PackageInfo().apply {
                packageName = LAVA_NOTE_PACKAGE
                applicationInfo =
                    ApplicationInfo().apply {
                        packageName = LAVA_NOTE_PACKAGE
                        uid = UID
                    }
                sign(if (signedLikeUs) "01" else "02")
            },
        )
        ShadowBinder.setCallingUid(UID)
    }

    @Suppress("DEPRECATION")
    private fun PackageInfo.sign(key: String) {
        signatures = arrayOf(Signature(key))
    }
}

/** [local] behind a Binder of its own, so that calls go through a Parcel as between processes. */
internal open class Remote(
    private val local: IBinder,
) : Binder() {
    var death: IBinder.DeathRecipient? = null

    override fun onTransact(
        code: Int,
        data: Parcel,
        reply: Parcel?,
        flags: Int,
    ): Boolean = local.transact(code, data, reply, flags)

    override fun linkToDeath(
        recipient: IBinder.DeathRecipient,
        flags: Int,
    ) {
        death = recipient
    }

    override fun unlinkToDeath(
        recipient: IBinder.DeathRecipient,
        flags: Int,
    ): Boolean {
        val known = death === recipient
        if (known) death = null
        return known
    }
}

/** Writes down what Lava Note is told. */
internal class RecordingEvents : ISyncEvents.Stub() {
    val log = ArrayList<String>()

    override fun onPeerChanged(peer: SyncPeer) {
        log += peer.text()
    }

    override fun onPeerRemoved(deviceId: String) {
        log += "$deviceId removed"
    }

    fun take(): List<String> = log.toList().also { log.clear() }
}

internal fun SyncPeer.text() =
    listOfNotNull(deviceId, name, "online".takeIf { online }, "allowed".takeIf { allowed }, "ready".takeIf { ready }).joinToString(" ")

internal fun device(
    id: String,
    state: String = "connected",
    trusted: Boolean = true,
    allowed: Boolean = false,
    ready: Boolean = false,
    supported: Boolean = false,
) = DeviceInfo(
    id = id,
    name = "Tablet",
    platform = "android",
    state = state,
    trusted = trusted,
    pairingCode = null,
    text = true,
    image = true,
    syncInGroup = true,
    groupCompatible = true,
    dataSyncSupported = supported,
    dataSyncEnabled = allowed,
    dataSyncReady = ready,
)
