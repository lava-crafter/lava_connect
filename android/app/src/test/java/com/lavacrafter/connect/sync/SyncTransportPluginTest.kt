// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.sync

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.PermissionInfo
import android.os.ParcelFileDescriptor
import com.lavacrafter.plugin.api.ILavaPlugin
import com.lavacrafter.plugin.api.PluginProtocol
import com.lavacrafter.plugin.sync.ISyncEvents
import com.lavacrafter.plugin.sync.ISyncTransport
import com.lavacrafter.plugin.sync.SyncProtocol
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowBinder

/** What Lava Note sees of this app: the devices, the channels to them and the manifest entry. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SyncTransportPluginTest {
    private val context: Context = RuntimeEnvironment.getApplication()
    private val peers = SyncPeers()
    private val events = RecordingEvents()

    @Before fun setUp() = FakeLavaNote.install(context)

    @After fun tearDown() = ShadowBinder.reset()

    private fun plugin(): ILavaPlugin = ILavaPlugin.Stub.asInterface(Remote(SyncTransportPlugin(context, peers)))

    private fun transport(): ISyncTransport =
        ISyncTransport.Stub.asInterface(
            Remote(plugin().getCapability(SyncProtocol.CAPABILITY, SyncProtocol.MAJOR, SyncProtocol.MINOR)),
        )

    private fun listed() = transport().peers().map { it.text() }

    /** A proxy, so that events are written to a Parcel. */
    private fun RecordingEvents.remote(): ISyncEvents = ISyncEvents.Stub.asInterface(Remote(this))

    @Test fun negotiatesOnlyTheSyncCapability() {
        val plugin = plugin()
        assertEquals(PluginProtocol.MINOR, plugin.negotiate(PluginProtocol.MAJOR, 0))
        assertEquals(-1, plugin.negotiate(PluginProtocol.MAJOR + 1, 0))
        assertNotNull(plugin.getCapability(SyncProtocol.CAPABILITY, 1, 0))
        assertNull(plugin.getCapability("com.lavacrafter.math", 1, 0))
        assertNull(plugin.getCapability(SyncProtocol.CAPABILITY, 2, 0))
        assertNull(plugin.getCapability(SyncProtocol.CAPABILITY, 1, SyncProtocol.MINOR + 1))
    }

    @Test fun refusesEveryCallOfAnotherApp() {
        val plugin = plugin()
        val transport = transport()
        ShadowBinder.setCallingUid(FakeLavaNote.UID + 1)
        assertThrows(SecurityException::class.java) { plugin.negotiate(PluginProtocol.MAJOR, 0) }
        assertThrows(SecurityException::class.java) { plugin.getCapability(SyncProtocol.CAPABILITY, 1, 0) }
        assertThrows(SecurityException::class.java) { transport.localDeviceId() }
        assertThrows(SecurityException::class.java) { transport.peers() }
        assertThrows(SecurityException::class.java) { transport.openChannel(PEER) }
        assertThrows(SecurityException::class.java) { transport.setListener(events) }
    }

    @Test fun withoutACoreThereIsNoIdAndNoChannel() {
        // An exception makes Lava Note try again; an unusable ID would make it give up.
        assertThrows(IllegalStateException::class.java) { transport().localDeviceId() }
        assertNull(transport().openChannel(PEER))
        assertTrue(listed().isEmpty())
    }

    @Test fun listsTrustedDevicesOnly() {
        peers.update(
            LOCAL,
            running = true,
            listOf(device(PEER, allowed = true, ready = true), device(OTHER, state = "available"), device("cccc", trusted = false)),
        )
        assertEquals(LOCAL, transport().localDeviceId())
        assertEquals(listOf("$PEER Tablet online allowed ready", "$OTHER Tablet"), listed())
        // A device that asks for a new pairing stays trusted but cannot be used meanwhile.
        peers.update(LOCAL, running = true, listOf(device(PEER, state = "pairing", allowed = true)))
        assertEquals(listOf("$PEER Tablet allowed"), listed())
    }

    @Test fun reportsWhatChanged() {
        transport().setListener(events.remote())
        peers.update(LOCAL, running = true, listOf(device(PEER), device(OTHER)))
        assertEquals(listOf("$PEER Tablet online", "$OTHER Tablet online"), events.take())
        peers.update(LOCAL, running = true, listOf(device(PEER), device(OTHER)))
        assertTrue(events.take().isEmpty())
        peers.update(LOCAL, running = true, listOf(device(PEER, allowed = true, ready = true), device(OTHER, trusted = false)))
        assertEquals(listOf("$PEER Tablet online allowed ready", "$OTHER removed"), events.take())
        // Paired again.
        peers.update(LOCAL, running = true, listOf(device(PEER, allowed = true, ready = true), device(OTHER)))
        assertEquals(listOf("$OTHER Tablet online"), events.take())
    }

    @Test fun aStoppedCoreMakesDevicesOfflineAndRemovesNone() {
        val ready = listOf(device(PEER, allowed = true, ready = true))
        transport().setListener(events.remote())
        peers.coreStarted { null }
        peers.update(LOCAL, running = true, ready)
        events.take()
        peers.coreStopped()
        assertEquals(listOf("$PEER Tablet allowed"), events.take())
        assertEquals(listOf("$PEER Tablet allowed"), listed())
        assertEquals(LOCAL, transport().localDeviceId())
        // The same devices once it runs again.
        peers.update(LOCAL, running = true, ready)
        assertEquals(listOf("$PEER Tablet online allowed ready"), events.take())
        // One that failed on its own still shows its last state.
        peers.update(LOCAL, running = false, ready)
        assertEquals(listOf("$PEER Tablet allowed"), events.take())
        peers.update(LOCAL, running = false, emptyList())
        assertTrue(events.take().isEmpty())
    }

    @Test fun onlyTheLastListenerHears() {
        val later = RecordingEvents()
        transport().setListener(events.remote())
        transport().setListener(later.remote())
        peers.update(LOCAL, running = true, listOf(device(PEER)))
        assertTrue(events.take().isEmpty())
        assertEquals(1, later.take().size)
        transport().setListener(null)
        peers.update(LOCAL, running = true, emptyList())
        assertTrue(later.take().isEmpty())
    }

    @Test fun forgetsAListenerWhoseProcessDied() {
        val first = Remote(events)
        peers.setListener(ISyncEvents.Stub.asInterface(first))
        val firstDeath = first.death!!
        val later = RecordingEvents()
        val second = Remote(later)
        peers.setListener(ISyncEvents.Stub.asInterface(second))
        assertNull(first.death)
        // News of the first one that comes late does not take the second one away.
        firstDeath.binderDied()
        peers.update(LOCAL, running = true, listOf(device(PEER)))
        assertEquals(1, later.take().size)
        second.death!!.binderDied()
        peers.update(LOCAL, running = true, emptyList())
        assertTrue(later.take().isEmpty())
    }

    @Test fun opensChannelsWhileTheCoreRuns() {
        val asked = ArrayList<String>()
        val pipe = ParcelFileDescriptor.createPipe()
        peers.coreStarted { id ->
            asked += id
            pipe[0]
        }
        transport().openChannel(PEER)!!.use { assertTrue(it.fileDescriptor.valid()) }
        assertNull(transport().openChannel("../$PEER"))
        assertNull(transport().openChannel(null))
        assertEquals(listOf(PEER), asked)
        pipe[1].close()

        peers.coreStarted { null }
        assertNull(transport().openChannel(PEER))
        peers.coreStarted { error("invalid native handle") }
        assertNull(transport().openChannel(PEER))
        peers.coreStarted { throw AssertionError("must not be asked") }
        peers.coreStopped()
        assertNull(transport().openChannel(PEER))
    }

    @Test fun theManifestGuardsTheService() {
        val packages = context.packageManager
        val permission = SyncProtocol.permission(LAVA_NOTE_PACKAGE)
        val service = packages.getServiceInfo(ComponentName(context, SyncTransportService::class.java), 0)
        assertTrue(service.exported)
        assertEquals(permission, service.permission)
        // The core runs in one process only.
        assertEquals(context.packageName, service.processName)
        val found = packages.queryIntentServices(Intent(SyncProtocol.ACTION_TRANSPORT).setPackage(context.packageName), 0)
        assertEquals(listOf(SyncTransportService::class.java.name), found.map { it.serviceInfo.name })
        assertEquals(PermissionInfo.PROTECTION_SIGNATURE, packages.getPermissionInfo(permission, 0).protection)
        val requested = packages.getPackageInfo(context.packageName, PackageManager.GET_PERMISSIONS).requestedPermissions!!
        assertTrue(permission in requested)
    }
}
