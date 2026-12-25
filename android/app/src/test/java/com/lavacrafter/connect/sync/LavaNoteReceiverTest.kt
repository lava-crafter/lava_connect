// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.sync

import android.content.ComponentName
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.ServiceConnection
import android.os.Binder
import android.os.IBinder
import android.os.Looper
import android.os.ParcelFileDescriptor
import com.lavacrafter.plugin.api.ILavaPlugin
import com.lavacrafter.plugin.api.PluginProtocol
import com.lavacrafter.plugin.sync.ISyncReceiver
import com.lavacrafter.plugin.sync.SyncProtocol
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.cancel
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowBinder
import java.util.concurrent.TimeUnit

/** Handing channels to Lava Note: every way it can end, and how long Lava Note stays bound. */
@OptIn(ExperimentalCoroutinesApi::class)
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class LavaNoteReceiverTest {
    private val application: Context = RuntimeEnvironment.getApplication()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val note = FakeNote()

    // Calls run in line, so each test decides the order of events itself.
    private val receiver = LavaNoteReceiver(note, scope, Dispatchers.Unconfined)
    private val far = ArrayList<ParcelFileDescriptor>()

    /** Lava Note's service, as Android would connect it. */
    private inner class FakeNote : ContextWrapper(application) {
        val connections = ArrayList<ServiceConnection>()
        var binds = 0
        var intent: Intent? = null
        var found = true
        var offers = true
        var answer: () -> Boolean = { true }
        var taken = 0

        override fun getApplicationContext(): Context = this

        override fun bindService(
            service: Intent,
            conn: ServiceConnection,
            flags: Int,
        ): Boolean {
            assertEquals(Context.BIND_AUTO_CREATE, flags)
            intent = service
            binds++
            connections += conn
            return found
        }

        override fun unbindService(conn: ServiceConnection) {
            check(connections.remove(conn)) { "not bound" }
        }

        val bound get() = connections.isNotEmpty()

        fun connect(service: IBinder = Remote(plugin)) {
            connections.last().onServiceConnected(NAME, service)
            idle()
        }

        private val incoming =
            object : ISyncReceiver.Stub() {
                override fun onIncomingChannel(
                    peerId: String,
                    channel: ParcelFileDescriptor,
                ): Boolean {
                    assertEquals(PEER, peerId)
                    return answer().also { if (it) taken++ }
                }
            }

        private val plugin =
            object : ILavaPlugin.Stub() {
                override fun negotiate(
                    major: Int,
                    minor: Int,
                ) = if (major == PluginProtocol.MAJOR) 0 else -1

                override fun getCapability(
                    capabilityId: String,
                    major: Int,
                    minor: Int,
                ): IBinder? = Remote(incoming).takeIf { offers && capabilityId == SyncProtocol.CAPABILITY }
            }
    }

    @Before fun setUp() = FakeLavaNote.install(application)

    @After fun tearDown() {
        scope.cancel()
        far.forEach { runCatching { it.close() } }
        ShadowBinder.reset()
    }

    private fun idle() = shadowOf(Looper.getMainLooper()).idle()

    private fun incoming(channelId: String): ParcelFileDescriptor {
        val pair = ParcelFileDescriptor.createPipe()
        far += pair[1]
        receiver.incoming(PEER, channelId) { pair[0] }
        idle()
        return pair[0]
    }

    private fun ParcelFileDescriptor.isOpen() = fileDescriptor.valid()

    @Test fun lavaNoteStaysBoundUntilItsLastChannelEnds() {
        val first = incoming("1")
        assertTrue(note.bound && first.isOpen())
        assertEquals(SyncProtocol.ACTION_RECEIVER, note.intent!!.action)
        assertEquals(LAVA_NOTE_PACKAGE, note.intent!!.`package`)
        assertTrue(note.intent!!.flags and Intent.FLAG_EXCLUDE_STOPPED_PACKAGES != 0)
        note.connect()
        val second = incoming("2")
        assertEquals(2, note.taken)
        assertEquals(1, note.binds)
        // Lava Note has its own copies by now.
        assertFalse(first.isOpen() || second.isOpen())
        receiver.ended("unknown")
        receiver.ended("1")
        assertTrue(note.bound)
        receiver.ended("2")
        assertFalse(note.bound)
        // The next channel starts over.
        incoming("3")
        note.connect()
        assertEquals(2, note.binds)
        assertEquals(3, note.taken)
    }

    @Test fun everyRefusalClosesTheChannelAndUnbinds() {
        for (answer in listOf<() -> Boolean>({ false }, { error("broken") }, { throw SecurityException("not you") })) {
            note.answer = answer
            val channel = incoming("1")
            note.connect()
            assertFalse(channel.isOpen())
            assertFalse(note.bound)
        }
        assertEquals(3, note.binds)
    }

    @Test fun aRefusalDoesNotUnbindWhileAnotherChannelIsOpen() {
        incoming("1")
        note.connect()
        note.answer = { false }
        assertFalse(incoming("2").isOpen())
        assertTrue(note.bound)
        receiver.ended("1")
        assertFalse(note.bound)
    }

    @Test fun aLavaNoteWithoutSyncGetsNothing() {
        note.offers = false
        val channel = incoming("1")
        note.connect()
        assertFalse(channel.isOpen() || note.bound)
        assertEquals(0, note.taken)
        val dead = incoming("2")
        note.connect(DeadBinder())
        assertFalse(dead.isOpen() || note.bound)
    }

    @Test fun aLavaNoteThatDoesNotConnectGetsNothing() {
        val waiting = incoming("1")
        shadowOf(Looper.getMainLooper()).idleFor(9, TimeUnit.SECONDS)
        assertTrue(waiting.isOpen() && note.bound)
        shadowOf(Looper.getMainLooper()).idleFor(1, TimeUnit.SECONDS)
        assertFalse(waiting.isOpen() || note.bound)

        val lost = incoming("2")
        note.connections.last().onNullBinding(NAME)
        idle()
        assertFalse(lost.isOpen() || note.bound)

        note.found = false
        assertFalse(incoming("3").isOpen() || note.bound)
    }

    @Test fun anotherAppUnderTheNameOfLavaNoteIsNotBound() {
        FakeLavaNote.install(application, signedLikeUs = false)
        assertFalse(incoming("1").isOpen())
        shadowOf(application.packageManager).deletePackage(LAVA_NOTE_PACKAGE)
        assertFalse(incoming("2").isOpen())
        assertEquals(0, note.binds)
    }

    @Test fun aChannelThatIsGoneDoesNotStartLavaNote() {
        receiver.incoming(PEER, "1") { null }
        receiver.incoming(PEER, "2") { error("invalid native handle") }
        idle()
        assertEquals(0, note.binds)
    }

    @Test fun aChannelMayEndBeforeLavaNoteHasAnswered() {
        note.answer = {
            receiver.ended("1")
            assertTrue("a call is under way", note.bound)
            true
        }
        incoming("1")
        note.connect()
        assertEquals(1, note.taken)
        assertFalse(note.bound)
    }

    @Test fun aDeadLavaNoteIsNotStartedAgainUntilThereIsAChannel() {
        incoming("1")
        note.connect()
        note.connections.last().onServiceDisconnected(NAME)
        assertFalse(note.bound)
        incoming("2")
        assertEquals(2, note.binds)
        note.connect()
        assertEquals(2, note.taken)
        // The core reports the end of the first one only now.
        receiver.ended("1")
        assertTrue(note.bound)
        receiver.ended("2")
        assertFalse(note.bound)
    }

    @Test fun stoppingTheCoreLetsGoOfEverything() {
        incoming("1")
        note.connect()
        receiver.stop()
        assertFalse(note.bound)

        val waiting = incoming("2")
        receiver.stop()
        idle()
        assertFalse(waiting.isOpen() || note.bound)

        // It works again with the next core.
        incoming("3")
        note.connect()
        assertEquals(2, note.taken)
        assertTrue(note.bound)
    }

    @Test fun lookingForLavaNoteBindsItOnlyForAMoment() {
        val found = scope.async { receiver.available() }
        assertTrue(note.bound)
        note.connect()
        assertEquals(true, found.getCompleted())
        assertFalse(note.bound)
        note.offers = false
        val nothing = scope.async { receiver.available() }
        note.connect()
        assertEquals(false, nothing.getCompleted())
        // Not while a channel needs it.
        note.offers = true
        incoming("1")
        note.connect()
        val again = scope.async { receiver.available() }
        idle()
        assertEquals(true, again.getCompleted())
        assertTrue(note.bound)
    }

    @Test fun noAnswerIsNotTakenForALavaNoteWithoutSync() {
        val slow = scope.async { receiver.available() }
        shadowOf(Looper.getMainLooper()).idleFor(10, TimeUnit.SECONDS)
        assertNull(slow.getCompleted())
        val dying = scope.async { receiver.available() }
        note.connect(DeadBinder())
        assertNull(dying.getCompleted())
        val stopped = scope.async { receiver.available() }
        receiver.stop()
        idle()
        assertNull(stopped.getCompleted())
        assertFalse(note.bound)
        // Not installed, or stopped by the user, is an answer.
        note.found = false
        assertEquals(false, scope.async { receiver.available() }.getCompleted())
    }

    private class DeadBinder : Binder() {
        override fun onTransact(
            code: Int,
            data: android.os.Parcel,
            reply: android.os.Parcel?,
            flags: Int,
        ): Boolean = throw android.os.DeadObjectException()
    }

    private companion object {
        val NAME = ComponentName(LAVA_NOTE_PACKAGE, "SyncReceiverService")
    }
}
