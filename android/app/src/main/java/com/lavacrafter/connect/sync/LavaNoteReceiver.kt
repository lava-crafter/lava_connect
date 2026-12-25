// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.sync

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.util.Log
import com.lavacrafter.plugin.api.ILavaPlugin
import com.lavacrafter.plugin.api.PeerIdentity
import com.lavacrafter.plugin.api.PluginProtocol
import com.lavacrafter.plugin.sync.ISyncReceiver
import com.lavacrafter.plugin.sync.SyncProtocol
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancelChildren
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

private const val TAG = "LavaNoteReceiver"
private const val BIND_TIMEOUT_MILLIS = 10_000L

/** Lava Note may be usable, but did not answer this time: it took too long, died or was updated. */
private class NoAnswerException(
    message: String,
) : Exception(message)

/**
 * Hands the channels other devices open to Lava Note. Binds its receiver, waking the app if needed,
 * and keeps it bound until the core has closed its end of every channel handed over, so that Android
 * does not end Lava Note in the middle of a transfer.
 *
 * Belongs to the main thread, which [scope] must run on; calls into Lava Note run on [io].
 */
internal class LavaNoteReceiver(
    private val context: Context,
    scope: CoroutineScope,
    private val io: CoroutineDispatcher = Dispatchers.IO,
) {
    private val scope = CoroutineScope(scope.coroutineContext + SupervisorJob(scope.coroutineContext.job))
    private var binding: Binding? = null

    /** Channels being handed over or in Lava Note's hands, by the core's channel ID. */
    private val channels = mutableSetOf<String>()

    /** Work that needs the binding now. */
    private var busy = 0

    private inner class Binding : ServiceConnection {
        /** Null once this binding can no longer be used. */
        val binder = CompletableDeferred<IBinder?>()

        override fun onServiceConnected(
            name: ComponentName?,
            service: IBinder,
        ) {
            binder.complete(service)
        }

        // Without unbinding, Android would start Lava Note again after a crash with nothing to do.
        override fun onServiceDisconnected(name: ComponentName?) = drop(this)

        override fun onBindingDied(name: ComponentName?) = drop(this)

        override fun onNullBinding(name: ComponentName?) = drop(this)
    }

    /**
     * A device opened a channel. [take] returns our end of it, or null if it is gone; the core
     * waits only a while for that, so it comes before Lava Note is started.
     */
    fun incoming(
        deviceId: String,
        channelId: String,
        take: () -> ParcelFileDescriptor?,
    ) {
        channels += channelId
        scope.launch {
            // Not cancellable: a descriptor that is not looked at would stay open.
            val taken = withContext(NonCancellable + io) { runCatching(take).getOrNull() }
            val accepted =
                taken?.use { channel ->
                    ensureActive()
                    handOver(deviceId, channel)
                } ?: false
            if (!accepted) ended(channelId)
        }
    }

    /** Closing our copy afterwards refuses the channel unless Lava Note has kept its own. */
    private suspend fun handOver(
        deviceId: String,
        channel: ParcelFileDescriptor,
    ): Boolean =
        try {
            whileBound { receiver ->
                withContext(io) {
                    try {
                        receiver.onIncomingChannel(deviceId, channel)
                    } catch (e: Exception) {
                        // It died, or threw.
                        Log.w(TAG, "Lava Note did not take a channel: $e")
                        false
                    }
                }
            } ?: false
        } catch (e: NoAnswerException) {
            Log.w(TAG, "a channel is refused: ${e.message}")
            false
        }

    /** The core closed its end of a channel; also called for channels that never got here. */
    fun ended(channelId: String) {
        if (channels.remove(channelId)) unbindIfIdle()
    }

    /**
     * Whether Lava Note is installed, trusted, and has something to sync; null if it did not answer
     * this time. Starts it for a moment.
     */
    suspend fun available(): Boolean? =
        try {
            whileBound { true } ?: false
        } catch (e: NoAnswerException) {
            Log.w(TAG, "cannot tell whether Lava Note can sync: ${e.message}")
            null
        }

    /** The core stopped: its channels are closed and it will not report their end any more. */
    fun stop() {
        scope.coroutineContext.job.cancelChildren()
        channels.clear()
        binding?.let(::drop)
    }

    /**
     * Null without calling [block] when Lava Note offers no receiver this app can use; throws
     * [NoAnswerException] when that could not be found out.
     */
    private suspend fun <T> whileBound(block: suspend (ISyncReceiver) -> T): T? {
        busy++
        try {
            val current = binding ?: bind() ?: return null
            val binder = withTimeoutOrNull(BIND_TIMEOUT_MILLIS) { current.binder.await() }
            if (binder == null) {
                drop(current)
                throw NoAnswerException("Lava Note did not connect")
            }
            return withContext(io) { ask(binder) }?.let { block(it) }
        } finally {
            busy--
            unbindIfIdle()
        }
    }

    private fun bind(): Binding? {
        val next = Binding()
        val bound =
            try {
                PeerIdentity.requireTrustedPackage(context, LAVA_NOTE_PACKAGE)
                // By default binding would start a stopped app: a user who force-stopped Lava Note does not want it back.
                val intent =
                    Intent(
                        SyncProtocol.ACTION_RECEIVER,
                    ).setPackage(LAVA_NOTE_PACKAGE).addFlags(Intent.FLAG_EXCLUDE_STOPPED_PACKAGES)
                context.bindService(intent, next, Context.BIND_AUTO_CREATE)
            } catch (e: SecurityException) {
                Log.i(TAG, "Lava Note cannot be used: $e")
                false
            }
        if (!bound) {
            // The system may still hold the connection after returning false.
            runCatching { context.unbindService(next) }
            return null
        }
        binding = next
        return next
    }

    private fun ask(binder: IBinder): ISyncReceiver? =
        try {
            val plugin = ILavaPlugin.Stub.asInterface(binder)
            if (plugin.negotiate(PluginProtocol.MAJOR, PluginProtocol.MINOR) < 0) {
                null
            } else {
                plugin
                    .getCapability(SyncProtocol.CAPABILITY, SyncProtocol.MAJOR, SyncProtocol.MINOR)
                    ?.let(ISyncReceiver.Stub::asInterface)
            }
        } catch (e: Exception) {
            throw NoAnswerException("Lava Note did not answer: $e")
        }

    private fun unbindIfIdle() {
        if (busy == 0 && channels.isEmpty()) binding?.let(::drop)
    }

    private fun drop(old: Binding) {
        old.binder.complete(null)
        if (binding !== old) return
        binding = null
        runCatching { context.unbindService(old) }
    }
}
