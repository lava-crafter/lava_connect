// SPDX-License-Identifier: GPL-3.0-or-later
package com.lavacrafter.connect.display

import android.annotation.SuppressLint
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.InputDevice
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.TextView
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import com.lavacrafter.connect.R
import com.lavacrafter.connect.nativecore.NativeCore
import kotlinx.coroutines.launch
import kotlin.math.roundToInt

/** Full-screen second screen: shows a host's virtual display and sends touch and mouse back. */
class DisplayActivity : ComponentActivity() {
    companion object {
        private const val EXTRA_DEVICE_ID = "device_id"
        private const val EXTRA_DEVICE_NAME = "device_name"

        /** How long the window size must hold before it is requested, so a rotation can finish. */
        private const val SETTLE_MS = 300L

        fun intent(
            context: Context,
            deviceId: String,
            deviceName: String,
        ) = Intent(context, DisplayActivity::class.java)
            .putExtra(EXTRA_DEVICE_ID, deviceId)
            .putExtra(EXTRA_DEVICE_NAME, deviceName)
    }

    private lateinit var deviceId: String
    private lateinit var deviceName: String
    private lateinit var container: FrameLayout
    private lateinit var surfaceView: SurfaceView
    private lateinit var message: TextView
    private var surfaceReady = false
    private var active: ActiveDisplay? = null
    private var decoder: DisplayDecoder? = null

    /** Whether this Activity has asked for (or found) a session yet. */
    private var requested = false
    private val handler = Handler(Looper.getMainLooper())
    private val sizeSettled = Runnable { matchWindow() }

    // The surface forwards raw touch to the host, which performs the clicks itself.
    @SuppressLint("ClickableViewAccessibility")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        deviceId = intent.getStringExtra(EXTRA_DEVICE_ID) ?: return finish()
        deviceName = intent.getStringExtra(EXTRA_DEVICE_NAME).orEmpty()
        // The window may rotate or be resized (Android 16+ ignores orientation locks on large
        // screens), so the stream is requested for the window's laid-out size and requested
        // again whenever that size changes shape.
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        if (Build.VERSION.SDK_INT >= 28) {
            // Use the whole panel, including beside a camera cutout.
            window.attributes =
                window.attributes.apply {
                    layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
                }
        }
        WindowCompat.setDecorFitsSystemWindows(window, false)
        surfaceView = SurfaceView(this)
        message =
            TextView(this).apply {
                setTextColor(Color.WHITE)
                gravity = Gravity.CENTER
                textSize = 18f
                text = getString(R.string.display_waiting, deviceName)
            }
        container =
            FrameLayout(this).apply {
                setBackgroundColor(Color.BLACK)
                addView(
                    surfaceView,
                    FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT, Gravity.CENTER),
                )
                addView(message, FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT))
                addOnLayoutChangeListener { _, left, top, right, bottom, oldLeft, oldTop, oldRight, oldBottom ->
                    if (right - left != oldRight - oldLeft || bottom - top != oldBottom - oldTop) {
                        // Layout params must not change during layout.
                        handler.post { fitSurface() }
                        handler.removeCallbacks(sizeSettled)
                        handler.postDelayed(sizeSettled, SETTLE_MS)
                    }
                }
            }
        setContentView(container)
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
        surfaceView.holder.addCallback(
            object : SurfaceHolder.Callback {
                override fun surfaceCreated(holder: SurfaceHolder) {
                    surfaceReady = true
                    startDecoder()
                }

                override fun surfaceChanged(
                    holder: SurfaceHolder,
                    format: Int,
                    width: Int,
                    height: Int,
                ) = Unit

                override fun surfaceDestroyed(holder: SurfaceHolder) {
                    surfaceReady = false
                    stopDecoder()
                }
            },
        )
        surfaceView.setOnTouchListener { view, event -> send(view, event) }
        surfaceView.setOnGenericMotionListener { view, event -> send(view, event) }
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) {
                DisplaySessions.status.collect { render(it) }
            }
        }
        requested =
            when (val status = DisplaySessions.status.value) {
                is DisplayStatus.Active -> status.display.deviceId == deviceId
                is DisplayStatus.Waiting -> status.deviceId == deviceId
                else -> false
            }
    }

    /** `singleTask`: connecting to another device reuses this screen for it. */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        val newId = intent.getStringExtra(EXTRA_DEVICE_ID) ?: return
        setIntent(intent)
        if (newId == deviceId) return
        // One second screen at a time: end this device's before asking the other.
        handler.removeCallbacks(sizeSettled)
        stopDecoder()
        DisplaySessions.stop(deviceId)
        active = null
        deviceId = newId
        deviceName = intent.getStringExtra(EXTRA_DEVICE_NAME).orEmpty()
        requested = false
        message.text = getString(R.string.display_waiting, deviceName)
        message.visibility = View.VISIBLE
        handler.post(sizeSettled)
    }

    /**
     * Requests a stream shaped like the window once it is laid out, and requests a new one when
     * the window's shape no longer matches the stream (it rotated or was resized). The size is
     * the window's own, not the display's, so a window that is not full screen still fills.
     */
    private fun matchWindow() {
        val width = container.width
        val height = container.height
        if (width <= 0 || height <= 0 || isFinishing) return
        if (!requested) {
            requested = true
            request(width, height)
            return
        }
        val display = active ?: return // Checked again when the requested stream starts.
        if (DisplayGeometry.needsNewStream(width, height, display.width, display.height)) {
            // The decoder must stop before the old session's handle is closed.
            stopDecoder()
            active = null
            message.text = getString(R.string.display_waiting, deviceName)
            message.visibility = View.VISIBLE
            request(width, height)
        }
    }

    /** Shows the stream at its own aspect ratio, centred, with black bars rather than stretched. */
    private fun fitSurface() {
        val display = active ?: return
        val (width, height) = DisplayGeometry.fitInside(display.width, display.height, container.width, container.height)
        val params = surfaceView.layoutParams as FrameLayout.LayoutParams
        if (params.width != width || params.height != height) {
            params.width = width
            params.height = height
            surfaceView.layoutParams = params
        }
    }

    private fun request(
        width: Int,
        height: Int,
    ) {
        val refresh =
            if (Build.VERSION.SDK_INT >= 30) {
                display?.refreshRate
            } else {
                @Suppress("DEPRECATION")
                windowManager.defaultDisplay.refreshRate
            } ?: 60f
        val limits = decoderLimits(width, height)
        try {
            DisplaySessions.request(
                deviceId,
                width,
                height,
                resources.displayMetrics.densityDpi,
                refresh.roundToInt().coerceIn(1, 240),
                limits.maxWidth,
                limits.maxHeight,
                limits.maxRefreshHz,
            )
        } catch (e: Exception) {
            Toast.makeText(this, e.message, Toast.LENGTH_LONG).show()
            finish()
        }
    }

    private fun render(status: DisplayStatus) {
        when (status) {
            is DisplayStatus.Active -> {
                if (status.display.deviceId != deviceId || active == status.display) return
                active = status.display
                surfaceView.holder.setFixedSize(status.display.width, status.display.height)
                fitSurface()
                message.visibility = View.GONE
                startDecoder()
                // The window may have changed while the stream was being set up.
                handler.removeCallbacks(sizeSettled)
                handler.postDelayed(sizeSettled, SETTLE_MS)
            }

            is DisplayStatus.Stopped -> {
                if (status.deviceId != deviceId) return
                Toast.makeText(this, getString(R.string.display_stopped, status.reason), Toast.LENGTH_LONG).show()
                DisplaySessions.reset()
                finish()
            }

            else -> {
                Unit
            }
        }
    }

    private fun startDecoder() {
        val display = active ?: return
        if (!surfaceReady || decoder != null) return
        decoder =
            DisplayDecoder(display.native, surfaceView.holder.surface, display.width, display.height) { reason ->
                runOnUiThread {
                    if (reason != null) Toast.makeText(this, reason, Toast.LENGTH_LONG).show()
                    if (!isFinishing) finish()
                }
            }.also { it.start() }
    }

    private fun stopDecoder() {
        decoder?.let {
            it.shutdown()
            it.join(1000)
        }
        decoder = null
    }

    private fun send(
        view: View,
        event: MotionEvent,
    ): Boolean {
        val display = active ?: return false
        val records =
            if (event.isFromSource(InputDevice.SOURCE_MOUSE)) {
                DisplayInput.mouse(
                    event.actionMasked,
                    event.x,
                    event.y,
                    view.width,
                    view.height,
                    event.actionButton,
                    event.getAxisValue(MotionEvent.AXIS_VSCROLL),
                    event.getAxisValue(MotionEvent.AXIS_HSCROLL),
                )
            } else if (event.isFromSource(InputDevice.SOURCE_TOUCHSCREEN)) {
                val pointers = (0 until event.pointerCount).map { Pointer(event.getPointerId(it), event.getX(it), event.getY(it)) }
                DisplayInput.touch(event.actionMasked, event.actionIndex, pointers, view.width, view.height)
            } else {
                return false
            }
        if (records.isNotEmpty()) NativeCore.displaySendInput(display.native, DisplayInput.encode(records))
        return true
    }

    override fun onStop() {
        super.onStop()
        handler.removeCallbacks(sizeSettled)
        if (!isChangingConfigurations) {
            stopDecoder()
            DisplaySessions.stop(deviceId)
            finish()
        }
    }
}
