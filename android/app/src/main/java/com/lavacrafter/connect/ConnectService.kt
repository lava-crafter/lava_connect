// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect

import android.app.*
import android.content.*
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Binder
import android.os.Build
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.util.Base64
import androidx.core.app.NotificationCompat
import androidx.core.content.FileProvider
import com.lavacrafter.connect.display.ActiveDisplay
import com.lavacrafter.connect.display.DisplaySessions
import com.lavacrafter.connect.link.WifiDirectLink
import com.lavacrafter.connect.nativecore.NativeCore
import com.lavacrafter.connect.sync.LavaNoteReceiver
import com.lavacrafter.connect.sync.SyncPeers
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.UUID
import java.util.concurrent.atomic.AtomicReference

data class DeviceInfo(
    val id: String,
    val name: String,
    val platform: String,
    val state: String,
    val trusted: Boolean,
    val pairingCode: String?,
    val text: Boolean,
    val image: Boolean,
    val syncInGroup: Boolean,
    val groupCompatible: Boolean,
    /** The peer can host a second screen for this device (known while connected). */
    val displaySupported: Boolean = false,
    val displayEnabled: Boolean = false,
    /** Both sides allow second screen and the peer is connected. */
    val displayReady: Boolean = false,
    /** `idle`, `requesting` or `active`. */
    val displayState: String = "idle",
    /** How the connected peer is reached: `lan` or `wifi_direct`; empty while offline. */
    val link: String = "",
    /** Both devices can bring up a Wi-Fi Direct link together (known while connected). */
    val directSupported: Boolean = false,
    val directEnabled: Boolean = false,
    /** Both sides allow Wi-Fi Direct and the peer is connected. */
    val directReady: Boolean = false,
    /** `idle`, `connecting`, `standby` (up, but the LAN is in use) or `up`. */
    val directState: String = "idle",
    val directFrequencyMhz: Int = 0,
    /** Use Wi-Fi Direct for the second screen without measuring the LAN first. */
    val preferDirect: Boolean = false,
    /** Why the connection uses its path (core `LinkReason`), empty if not chosen yet. */
    val linkReason: String = "",
    /** Last measured rates in kbit/s, 0 if not measured. */
    val lanKbps: Int = 0,
    val directKbps: Int = 0,
    /** Both devices can sync data of apps (known while connected). */
    val dataSyncSupported: Boolean = false,
    val dataSyncEnabled: Boolean = false,
    /** Both sides allow data sync and the peer is connected. */
    val dataSyncReady: Boolean = false,
)

data class ClipboardGroup(
    val id: String,
    val name: String,
    val members: List<String>,
)

data class ConnectState(
    val running: Boolean = false,
    val localId: String = "",
    val localName: String = "",
    val devices: List<DeviceInfo> = emptyList(),
    val error: String? = null,
    val imageAvailable: Boolean = false,
    val activeGroupId: String = "00000000-0000-0000-0000-000000000000",
    val groups: List<ClipboardGroup> = emptyList(),
    val backgroundRead: String? = null,
    /** UDP port the core is bound to, and this device's `ip:port` addresses (IPv4 first). */
    val listenPort: Int = 0,
    val addresses: List<String> = emptyList(),
    /** Lava Note can sync over this app, as of the last [ConnectService.checkLavaNote]. */
    val lavaNoteAvailable: Boolean = false,
)

class ConnectService : Service() {
    private companion object {
        const val CLIPBOARD_WRITE_ERROR = "Unable to write received clipboard; return to the app to retry"
    }

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)

    @Volatile private var handle = 0L
    private var starting = false
    private var coreJob: Job? = null

    @Volatile private var destroyed = false
    private var lock: WifiManager.MulticastLock? = null
    private val _state = MutableStateFlow(ConnectState())
    private var lastCoreError: String? = null
    val state = _state.asStateFlow()
    private var foreground = false
    private var applyPending: (() -> Unit)? = null
    private val pendingClipboard = PendingClipboard<ClipData>()
    private var latestImage: Uri? = null
    private val binder = LocalBinder()
    private val clipboard by lazy { getSystemService(ClipboardManager::class.java) }
    private var logWatcher: Job? = null
    private var wifiDirect: WifiDirectLink? = null
    private val lavaNote by lazy { LavaNoteReceiver(this, scope) }

    // Owned by the current watcher; a stopped watcher must never touch its successor's process.
    private var logProcess: AtomicReference<Process?>? = null
    private val readThrottle = ReadThrottle()

    // Intentionally empty: in the background Android refuses to call it and logs the denial
    // that the log watcher reacts to. Foreground sending stays in MainActivity's listener.
    private val denialTrigger = ClipboardManager.OnPrimaryClipChangedListener { }

    inner class LocalBinder : Binder() {
        fun service() = this@ConnectService
    }

    override fun onBind(intent: Intent?): IBinder = binder

    override fun onStartCommand(
        intent: Intent?,
        flags: Int,
        startId: Int,
    ): Int {
        try {
            if (!foreground) {
                startForeground(1, notification())
                foreground = true
            }
            if (handle == 0L && !starting) startCore()
        } catch (e: Exception) {
            fail(e.message ?: "Unable to start foreground service")
            endConnection()
            stopSelf()
        }
        return START_NOT_STICKY
    }

    private fun notification(): Notification {
        getSystemService(
            NotificationManager::class.java,
        ).createNotificationChannel(NotificationChannel("connection", "Lava Connect", NotificationManager.IMPORTANCE_LOW))
        val open =
            PendingIntent.getActivity(
                this,
                0,
                Intent(this, MainActivity::class.java),
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
            )
        return NotificationCompat
            .Builder(
                this,
                "connection",
            ).setSmallIcon(
                android.R.drawable.stat_sys_data_bluetooth,
            ).setContentTitle("Lava Connect is active")
            .setContentIntent(open)
            .setOngoing(true)
            .build()
    }

    private fun startCore() {
        starting = true
        lastCoreError = null
        scope.launch {
            // Lets restartCore() wait for this loop to stop before reusing the identity.
            coreJob = coroutineContext.job
            try {
                val wifi = getSystemService(WIFI_SERVICE) as WifiManager
                lock =
                    wifi.createMulticastLock("lava-connect-mdns").apply {
                        setReferenceCounted(false)
                        acquire()
                    }
                // Always publish or dispose the native handle, even if Service dies during startup.
                withContext(NonCancellable + Dispatchers.IO) {
                    val key = StorageIdentity.getOrCreate(filesDir)
                    val port = ConnectionPreferences.port(this@ConnectService).value

                    fun create(port: Int) =
                        NativeCore.create(
                            File(filesDir, "core").absolutePath,
                            android.os.Build.MODEL
                                .take(64),
                            key,
                            port,
                            WifiDirectLink.support(this@ConnectService),
                            dataSync = true,
                        )
                    val native =
                        try {
                            create(port)
                        } catch (e: IllegalStateException) {
                            // Another app may hold the chosen port; keep syncing on a random one.
                            // A second failure (e.g. the identity lock) is the real error.
                            if (port == 0) throw e
                            create(0).also {
                                fail(getString(R.string.error_port_unavailable, port, e.message.orEmpty()))
                            }
                        }
                    withContext(NonCancellable + Dispatchers.Main) {
                        if (destroyed) {
                            NativeCore.stop(native)
                        } else {
                            handle = native
                            DisplaySessions.commands = { command -> NativeCore.command(native, command.toString()) }
                            SyncPeers.shared.coreStarted { deviceId -> syncChannel(NativeCore.syncOpen(native, deviceId)) }
                            wifiDirect =
                                WifiDirectLink(this@ConnectService, scope) { command ->
                                    if (handle == native) NativeCore.command(native, command.toString())
                                }
                            updateBackgroundRead()
                        }
                    }
                }
                check(handle != 0L) { "Native core failed to start" }
                val native = handle
                while (isActive && !destroyed) {
                    val (snapshot, events) =
                        withContext(Dispatchers.IO) {
                            JSONObject(NativeCore.snapshot(native)) to
                                JSONArray(NativeCore.events(native))
                        }
                    val list = snapshot.optJSONArray("devices") ?: JSONArray()
                    val groupList = snapshot.getJSONArray("groups")
                    val groups =
                        (0 until groupList.length()).map { i ->
                            val group = groupList.getJSONObject(i)
                            val members = group.getJSONArray("members")
                            ClipboardGroup(
                                group.getString("id"),
                                group.getString("name"),
                                (0 until members.length()).map { members.getString(it) },
                            )
                        }
                    val activeGroupId = snapshot.getString("active_group_id")
                    val addressList = snapshot.optJSONArray("addresses") ?: JSONArray()
                    val addresses = (0 until addressList.length()).map { addressList.getString(it) }
                    if (activeGroupId != _state.value.activeGroupId || groups != _state.value.groups) {
                        // Do not apply a failed write from a previous group after switching.
                        pendingClipboard.clear()
                        latestImage = null
                        _state.value = _state.value.copy(imageAvailable = false)
                    }
                    val devices =
                        (0 until list.length()).map { i ->
                            list.getJSONObject(i).let { d ->
                                DeviceInfo(
                                    d.optString("id"),
                                    d.optString("name"),
                                    d.optString("platform"),
                                    d.optString("state"),
                                    d.optBoolean("trusted"),
                                    d.optString("pairing_code").takeUnless {
                                        it ==
                                            "null" ||
                                            it.isBlank()
                                    },
                                    d.optBoolean("text_enabled"),
                                    d.optBoolean("image_enabled"),
                                    d.optBoolean("sync_in_group"),
                                    d.optBoolean("group_compatible"),
                                    d.optBoolean("display_supported"),
                                    d.optBoolean("display_enabled"),
                                    d.optBoolean("display_ready"),
                                    d.optString("display_state", "idle"),
                                    d.optString("link"),
                                    d.optBoolean("direct_supported"),
                                    d.optBoolean("direct_enabled"),
                                    d.optBoolean("direct_ready"),
                                    d.optString("direct_state", "idle"),
                                    d.optInt("direct_frequency_mhz"),
                                    d.optBoolean("prefer_direct"),
                                    d.optString("link_reason"),
                                    d.optInt("lan_kbps"),
                                    d.optInt("direct_kbps"),
                                    d.optBoolean("data_sync_supported"),
                                    d.optBoolean("data_sync_enabled"),
                                    d.optBoolean("data_sync_ready"),
                                )
                            }
                        }
                    // The core keeps its last error in every snapshot (and also reports it as an
                    // "error" event). Only surface it when it changes, so a dismissed error stays gone.
                    val coreError = snapshot.optString("error").takeUnless { it == "null" || it.isBlank() }
                    val newCoreError = coreError?.takeIf { it != lastCoreError }
                    lastCoreError = coreError
                    _state.value =
                        _state.value.copy(
                            running = snapshot.optBoolean("running"),
                            localId = snapshot.optString("device_id"),
                            localName = snapshot.optString("device_name"),
                            devices = devices,
                            groups = groups,
                            activeGroupId = activeGroupId,
                            listenPort = snapshot.optInt("listen_port"),
                            addresses = addresses,
                            error = newCoreError ?: _state.value.error,
                        )
                    SyncPeers.shared.update(_state.value.localId, _state.value.running, devices)
                    processEvents(events)
                    delay(400)
                }
            } catch (
                e: CancellationException,
            ) {
                throw e
            } catch (
                e: LinkageError,
            ) {
                fail("Native library missing: build with scripts/build-android.sh")
                endConnection()
                stopSelf()
            } catch (
                e: Exception,
            ) {
                fail(e.message ?: "Connection service failed")
                endConnection()
                stopSelf()
            } finally {
                starting = false
            }
        }
    }

    private suspend fun processEvents(events: JSONArray) {
        for (i in 0 until events.length()) {
            val event = events.getJSONObject(i)
            when (event.optString("type")) {
                "error" -> {
                    fail(event.optString("message"))
                }

                "display_started" -> {
                    if (event.optString("role") != "sink") continue
                    val native = NativeCore.displayOpen(requireHandle(), event.getString("session_id"))
                    if (native != 0L) {
                        DisplaySessions
                            .started(
                                ActiveDisplay(
                                    event.getString("device_id"),
                                    event.getString("session_id"),
                                    event.getInt("width"),
                                    event.getInt("height"),
                                    event.getInt("refresh_hz"),
                                    native,
                                ),
                            ).forEach { NativeCore.displayClose(it) }
                    }
                }

                "link_requested" -> {
                    wifiDirect?.request(event) ?: NativeCore.command(
                        requireHandle(),
                        JSONObject()
                            .put("type", "link_failed")
                            .put("link_id", event.getString("link_id"))
                            .put("reason", "Wi-Fi Direct is unavailable")
                            .toString(),
                    )
                }

                "link_released" -> {
                    wifiDirect?.release(event.getString("link_id"))
                }

                "sync_incoming" -> {
                    val native = requireHandle()
                    val channelId = event.getString("channel_id")
                    lavaNote.incoming(event.getString("device_id"), channelId) {
                        syncChannel(NativeCore.syncTake(native, channelId))
                    }
                }

                "sync_ended" -> {
                    lavaNote.ended(event.getString("channel_id"))
                }

                "display_stopped" -> {
                    DisplaySessions
                        .stopped(event.getString("device_id"), event.getString("session_id"), event.optString("reason"))
                        ?.let { NativeCore.displayClose(it) }
                }

                "clipboard_received" -> {
                    try {
                        val groupId = event.getString("group_id")
                        val deviceId = event.getString("device_id")
                        val state = _state.value
                        if (groupId != state.activeGroupId ||
                            state.groups.none { it.id == groupId && deviceId in it.members } ||
                            state.devices.none { it.id == deviceId && it.trusted }
                        ) {
                            continue
                        }
                        val mime = event.getString("mime_type")
                        val clip =
                            withContext(Dispatchers.IO) {
                                val data = Base64.decode(event.getString("data"), Base64.NO_WRAP)
                                require(data.size <= ClipboardImages.LIMIT) { "Clipboard exceeds 8 MiB" }
                                if (mime == "text/plain") {
                                    ClipData.newPlainText("Lava Connect", data.toString(Charsets.UTF_8))
                                } else {
                                    require(mime == "image/png")
                                    ClipboardImages.validate(data)
                                    val dir = File(cacheDir, "shared").apply { mkdirs() }
                                    val file = File(dir, "${UUID.randomUUID()}.png").apply { writeBytes(data) }
                                    val uri = FileProvider.getUriForFile(this@ConnectService, "$packageName.files", file)
                                    // Keep several previous URIs usable while bounding cache growth.
                                    dir
                                        .listFiles()
                                        ?.sortedByDescending { it.lastModified() }
                                        ?.drop(8)
                                        ?.forEach { it.delete() }
                                    ClipData("Lava Connect image", arrayOf("image/png"), ClipData.Item(uri))
                                }
                            }
                        pendingClipboard.offer(clip, event.getString("content_hash"))
                        if (mime ==
                            "image/png"
                        ) {
                            latestImage = clip.getItemAt(0).uri
                            _state.value = _state.value.copy(imageAvailable = true)
                        }
                        // Android restricts background reads, not ordinary clipboard writes.
                        // Receiving must not depend on an Activity being RESUMED.
                        applyReceivedClipboard()
                    } catch (e: Exception) {
                        fail(e.message ?: "Unable to receive clipboard")
                    }
                }
            }
        }
    }

    fun setForeground(callback: (() -> Unit)?) {
        applyPending = callback
        // Android 13+ asks before granting log access, which only works in the foreground,
        // so (re)start a stopped watcher whenever the UI is shown.
        if (callback != null) updateBackgroundRead()
        callback?.invoke()
    }

    /** Starts or stops the KDE Connect-style log watcher to match settings and permissions. */
    fun updateBackgroundRead() {
        val wanted = !destroyed && handle != 0L && BackgroundRead.enabled(this) && BackgroundRead.ready(this)
        if (wanted && logWatcher?.isActive != true) {
            startLogWatcher()
        } else if (!wanted) {
            stopLogWatcher()
        }
    }

    private fun startLogWatcher() {
        clipboard.addPrimaryClipChangedListener(denialTrigger)
        val matcher = DenialLogMatcher(packageName)
        // Only follow ClipboardService errors logged from now on.
        val since = SimpleDateFormat("yyyy-MM-dd HH:mm:ss.SSS", Locale.US).format(Date())
        val owned = AtomicReference<Process?>()
        logProcess = owned
        val consent = Build.VERSION.SDK_INT >= 33
        _state.value = _state.value.copy(backgroundRead = if (consent) "Waiting for log access" else "Background reading active")
        logWatcher =
            scope.launch {
                val ended =
                    try {
                        withContext(Dispatchers.IO) {
                            fun logcat(vararg args: String) =
                                ProcessBuilder("logcat", *args).redirectErrorStream(true).start().also {
                                    owned.set(it)
                                    // stopLogWatcher cancels before it destroys, so a stop that missed the
                                    // process is seen here instead of leaving logcat blocked in readLine.
                                    ensureActive()
                                }
                            if (consent) {
                                // Android 13+ asks the user whenever a log reader starts. "Don't allow"
                                // may leave logcat running with only this app's lines, so check that
                                // system lines are visible before relying on the watcher. The dump does
                                // not wait for the dialog and sees nothing while it is open; closing it
                                // resumes MainActivity, whose setForeground restarts this check against
                                // the answer Android remembers for a while. An unknown option prints an
                                // error line and keeps the old behavior.
                                val probe = logcat("-d", "--uid=${android.os.Process.SYSTEM_UID}")
                                val visible =
                                    probe.inputStream.bufferedReader().useLines { lines ->
                                        lines.any { !it.startsWith("--------- ") }
                                    }
                                owned.compareAndSet(probe, null)
                                probe.destroy()
                                if (!visible) return@withContext "Log access was not allowed; reopen Lava Connect and choose Allow"
                                withContext(Dispatchers.Main) {
                                    _state.value =
                                        _state.value.copy(backgroundRead = "Background reading active")
                                }
                            }
                            val process = logcat("-T", since, BackgroundRead.logcatFilter(), "*:S")
                            process.inputStream.bufferedReader().useLines { lines ->
                                for (line in lines) {
                                    // Log lines are never stored or sent; only the match is used.
                                    if (matcher.matches(line)) withContext(Dispatchers.Main) { launchBackgroundReader() }
                                }
                            }
                            "Log access ended; open Lava Connect to resume background reading"
                        }
                    } catch (e: CancellationException) {
                        throw e
                    } catch (e: Exception) {
                        e.message ?: "Unable to read system log"
                    } finally {
                        owned.getAndSet(null)?.destroy()
                    }
                // A stopped watcher's listener and state already belong to stopLogWatcher or a successor.
                if (logWatcher !== coroutineContext.job) return@launch
                logWatcher = null
                logProcess = null
                clipboard.removePrimaryClipChangedListener(denialTrigger)
                _state.value = _state.value.copy(backgroundRead = ended)
            }
    }

    private fun stopLogWatcher() {
        logWatcher?.cancel()
        logWatcher = null
        // Destroying the process closes the stream that blocks the IO thread.
        logProcess?.getAndSet(null)?.destroy()
        logProcess = null
        clipboard.removePrimaryClipChangedListener(denialTrigger)
        _state.value = _state.value.copy(backgroundRead = null)
    }

    private fun launchBackgroundReader() {
        val wait = readThrottle.schedule(SystemClock.elapsedRealtime()) ?: return
        val watcher = logWatcher
        if (wait == 0L) {
            startBackgroundReader()
        } else {
            // A copy right after the previous launch is read late rather than dropped.
            scope.launch {
                delay(wait)
                if (watcher != null && watcher === logWatcher) startBackgroundReader()
            }
        }
    }

    private fun startBackgroundReader() {
        try {
            startActivity(ClipboardReadActivity.intent(this))
        } catch (e: Exception) {
            _state.value = _state.value.copy(backgroundRead = e.message ?: "Unable to open clipboard reader")
        }
    }

    fun applyReceivedClipboard() {
        try {
            val applied =
                pendingClipboard.apply(
                    markApplied = { hash ->
                        NativeCore.command(
                            requireHandle(),
                            JSONObject().put("type", "mark_clipboard_applied").put("content_hash", hash).toString(),
                        )
                    },
                    write = { clip ->
                        readThrottle.localWrite(SystemClock.elapsedRealtime())
                        clipboard.setPrimaryClip(clip)
                    },
                )
            if (applied && _state.value.error == CLIPBOARD_WRITE_ERROR) {
                _state.value = _state.value.copy(error = null)
            }
        } catch (_: Exception) {
            // Keep the latest received clip. setForeground retries without reading
            // the clipboard, and a platform refusal must not stop the connection.
            fail(CLIPBOARD_WRITE_ERROR)
        }
    }

    fun receivedImage(): Uri? = latestImage

    fun sendCurrentClipboard() {
        val clip = clipboard.primaryClip ?: error("Clipboard is empty")
        work { sendClip(clip) }
    }

    /** Clip read by [ClipboardReadActivity] without an explicit user action. */
    fun sendBackgroundClip(clip: ClipData) {
        // Password managers mark secrets sensitive; only an explicit send may forward them.
        if (clip.description.extras?.getBoolean("android.content.extra.IS_SENSITIVE") == true) return
        work { sendClip(clip) }
    }

    /** Runs on the IO dispatcher: resolving URI clips queries and may read content providers. */
    private fun sendClip(clip: ClipData) {
        require(clip.itemCount > 0)
        val item = clip.getItemAt(0)
        if (item.uri != null &&
            (clip.description.hasMimeType("image/*") || contentResolver.getType(item.uri)?.startsWith("image/") == true)
        ) {
            sendImageNow(item.uri)
        } else {
            sendBytes("text/plain", (item.text?.toString() ?: item.coerceToText(this).toString()).toByteArray(Charsets.UTF_8))
        }
    }

    fun sendImage(uri: Uri) {
        work { sendImageNow(uri) }
    }

    private fun sendImageNow(uri: Uri) {
        val png =
            contentResolver.openInputStream(uri)?.use { ClipboardImages.png(ClipboardImages.read(it)) } ?: error("Cannot open image")
        sendBytes("image/png", png)
    }

    fun sendText(text: String) {
        work { sendBytes("text/plain", text.toByteArray(Charsets.UTF_8)) }
    }

    fun sendPng(bytes: ByteArray) {
        work {
            ClipboardImages.validate(bytes)
            sendBytes("image/png", bytes)
        }
    }

    fun command(value: JSONObject) {
        val native = requireHandle()
        work { NativeCore.command(native, value.toString()) }
    }

    private fun sendBytes(
        mime: String,
        bytes: ByteArray,
    ) {
        require(bytes.size <= ClipboardImages.LIMIT) { "Clipboard exceeds 8 MiB" }
        NativeCore.command(
            requireHandle(),
            JSONObject()
                .put(
                    "type",
                    "send_clipboard",
                ).put("mime_type", mime)
                .put("data", Base64.encodeToString(bytes, Base64.NO_WRAP))
                .toString(),
        )
    }

    /**
     * Restarts the native core so a changed listening port takes effect. The polling loop is
     * stopped first so it never touches the old handle, and the old core is stopped (releasing
     * its identity lock) before the new one starts.
     */
    fun restartCore() {
        if (destroyed) return
        scope.launch {
            coreJob?.cancelAndJoin()
            stopSync()
            stopLogWatcher()
            wifiDirect?.close()
            wifiDirect = null
            val native = handle
            handle = 0L
            if (native != 0L) withContext(NonCancellable + Dispatchers.IO) { runCatching { NativeCore.stop(native) } }
            lock?.let { if (it.isHeld) it.release() }
            lock = null
            _state.value = _state.value.copy(running = false)
            if (!destroyed) startCore()
        }
    }

    /** Owns the descriptor of a data sync channel; the core returns -1 when there is none. */
    private fun syncChannel(descriptor: Int): ParcelFileDescriptor? = if (descriptor < 0) null else ParcelFileDescriptor.adoptFd(descriptor)

    /** Before the core stops: it reports nothing afterwards. */
    private fun stopSync() {
        SyncPeers.shared.coreStopped()
        lavaNote.stop()
    }

    /** Looks whether Lava Note can sync, which starts it for a moment; see [ConnectState.lavaNoteAvailable]. */
    fun checkLavaNote() {
        scope.launch {
            // Before reading the state, which changes while this waits.
            val available = lavaNote.available() ?: return@launch
            _state.value = _state.value.copy(lavaNoteAvailable = available)
        }
    }

    private fun requireHandle(): Long = handle.also { check(it != 0L) { "Connection service is not running" } }

    private fun work(action: () -> Unit) {
        scope.launch {
            try {
                withContext(Dispatchers.IO) { action() }
            } catch (e: Exception) {
                fail(e.message ?: "Clipboard operation failed")
            }
        }
    }

    private fun fail(message: String) {
        _state.value = _state.value.copy(error = message)
    }

    /** The UI has shown the current error; drop it so the next state emission does not repeat it. */
    fun clearError() {
        _state.value = _state.value.copy(error = null)
    }

    override fun onDestroy() {
        destroyed = true
        applyPending = null
        scope.cancel()
        endConnection()
        super.onDestroy()
    }

    private fun endConnection() {
        stopLogWatcher()
        wifiDirect?.close()
        wifiDirect = null
        DisplaySessions.commands = null
        stopSync()
        if (handle != 0L) {
            runCatching { NativeCore.stop(handle) }
            handle = 0L
        }
        lock?.let { if (it.isHeld) it.release() }
        lock = null
        if (foreground) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            foreground = false
        }
        _state.value = _state.value.copy(running = false)
    }
}
