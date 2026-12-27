package com.carriez.flutter_hbb

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.hardware.input.InputManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import androidx.annotation.RequiresApi
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.android.FlutterView
import io.flutter.plugin.common.BinaryMessenger
import io.flutter.plugin.common.MethodChannel

internal class HardwareInput(private val activity: MainActivity, messenger: BinaryMessenger) :
    InputManager.InputDeviceListener {

    private data class KeyId(val device: Int, val keyCode: Int, val scanCode: Int)

    private data class KeyRoute(
        val downTime: Long,
        val remote: Boolean,
        var repeat: Int = 0,
        var up: Boolean = false,
        var released: Boolean = false,
    )

    private val channel = MethodChannel(messenger, "org.rustdesk.rustdesk/hardware_input")
    private val inputManager = activity.getSystemService(Context.INPUT_SERVICE) as InputManager
    private val nativeKeyboard = Build.VERSION.SDK_INT >= Build.VERSION_CODES.BAKLAVA &&
        Build.VERSION.SDK_INT_FULL >= Build.VERSION_CODES_FULL.BAKLAVA_1
    private val keys = mutableMapOf<KeyId, KeyRoute>()
    private val pressedButtons = mutableMapOf<Int, Int>()
    private var generation = -1L
    private var authorizationGeneration = -1L
    private var active = false
    private var resumed = false
    private var focused = false
    private var accepting = false
    private var capturePointer = false
    private var pointerTarget: FlutterView? = null
    private var captureGeneration: Long? = null
    private var awaitingPointerRelease = false

    init {
        inputManager.registerInputDeviceListener(this, Handler(Looper.getMainLooper()))
        channel.setMethodCallHandler { call, result ->
            when (call.method) {
                "setActive" -> {
                    val args = call.arguments as? Map<*, *>
                    val nextGeneration = when (val value = args?.get("generation")) {
                        is Int -> value.toLong()
                        is Long -> value
                        else -> null
                    }
                    val nextActive = args?.get("active") as? Boolean
                    val nextCapture = args?.get("capturePointer") as? Boolean
                    if (nextGeneration == null || nextGeneration < 0 ||
                        nextActive == null || nextCapture == null) {
                        result.error("bad_arguments", "Expected generation, active and capturePointer", null)
                    } else {
                        if (nextGeneration >= generation) {
                            if (nextGeneration != generation) suspendInput()
                            generation = nextGeneration
                            active = nextActive
                            capturePointer = nextCapture
                            refresh()
                        }
                        result.success(null)
                    }
                }
                "openKeyboardSettings" -> {
                    if (nativeKeyboard) {
                        result.error("not_required", "This Android version uses native keyboard capture", null)
                    } else {
                        try {
                            activity.startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
                            result.success(null)
                        } catch (e: ActivityNotFoundException) {
                            result.error("settings_unavailable", e.message, null)
                        }
                    }
                }
                else -> result.notImplemented()
            }
        }
    }

    fun onResume() {
        resumed = true
        focused = activity.hasWindowFocus()
        refresh()
    }

    fun onPause() {
        resumed = false
        suspendInput()
    }

    fun onWindowFocusChanged(hasFocus: Boolean) {
        focused = hasFocus
        refresh()
    }

    fun close() {
        active = false
        suspendInput()
        inputManager.unregisterInputDeviceListener(this)
        channel.setMethodCallHandler(null)
        keys.clear()
    }

    private fun refresh() {
        if (!(active && resumed && focused)) {
            suspendInput()
            return
        }
        if (!accepting) {
            accepting = true
            if (nativeKeyboard) {
                setKeyboardCapture(true)
            } else {
                HardwareKeyboardService.owner = this
            }
        }
        if (!nativeKeyboard && !HardwareKeyboardService.connected &&
            authorizationGeneration != generation && InputDevice.getDeviceIds().any { id ->
                InputDevice.getDevice(id)?.let {
                    !it.isVirtual && it.supportsSource(InputDevice.SOURCE_KEYBOARD) &&
                        it.keyboardType == InputDevice.KEYBOARD_TYPE_ALPHABETIC
                } == true
            }) {
            authorizationGeneration = generation
            channel.invokeMethod("keyboardAuthorizationRequired", mapOf("generation" to generation))
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) updatePointer()
    }

    private fun suspendInput() {
        if (accepting) {
            accepting = false
            if (HardwareKeyboardService.owner === this) HardwareKeyboardService.owner = null
            if (nativeKeyboard) setKeyboardCapture(false)
            releaseInput()
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) stopPointer()
    }

    @RequiresApi(Build.VERSION_CODES.BAKLAVA)
    private fun setKeyboardCapture(enabled: Boolean) {
        val window = activity.window
        val attributes = window.attributes
        attributes.setKeyboardCaptureEnabled(enabled)
        window.attributes = attributes
    }

    private fun releaseInput(device: Int? = null) {
        val args = mutableMapOf<String, Any>("generation" to generation)
        if (device == null) {
            keys.values.filter { it.remote }.forEach { it.released = true }
            pressedButtons.clear()
        } else {
            args["device"] = device
            keys.keys.removeAll { it.device == device }
            pressedButtons.remove(device)
        }
        channel.invokeMethod("releaseInput", args)
    }

    fun onActivityKey(event: KeyEvent): Boolean {
        if (accepting && captureGeneration == generation && event.keyCode == KeyEvent.KEYCODE_BACK &&
            (event.isFromSource(InputDevice.SOURCE_MOUSE) ||
                event.isFromSource(InputDevice.SOURCE_MOUSE_RELATIVE))) {
            // The same mouse gesture arrives as a MotionEvent; don't also navigate Android Back.
            return true
        }
        return routeKey(event)
    }

    fun onAccessibilityKey(event: KeyEvent): Boolean =
        accepting && activity.hasWindowFocus() && routeKey(event)

    private fun routeKey(event: KeyEvent): Boolean {
        val down = event.action == KeyEvent.ACTION_DOWN
        if (!down && event.action != KeyEvent.ACTION_UP) return false
        if (!event.isFromSource(InputDevice.SOURCE_KEYBOARD) ||
            event.flags and KeyEvent.FLAG_SOFT_KEYBOARD != 0 ||
            event.device?.let { it.isVirtual || it.keyboardType == InputDevice.KEYBOARD_TYPE_NONE } != false ||
            isLocalKey(event.keyCode)) return false

        val id = KeyId(event.deviceId, event.keyCode, event.scanCode)
        val route = keys[id]?.takeIf {
            // Through Android 13 a chord's last key-down can supply the time for every key-up.
            it.downTime == event.downTime ||
                (!down && Build.VERSION.SDK_INT <= Build.VERSION_CODES.TIRAMISU &&
                    it.remote && !it.released && event.downTime > it.downTime)
        }
        if (route == null) {
            // Starting mid-press would route an up or repeat without ever routing the down.
            if (!down || event.repeatCount != 0) return false
            keys[id] = KeyRoute(event.downTime, remote = accepting)
            if (!accepting) return false
        } else {
            if (!route.remote) {
                if (!down) keys.remove(id)
                return false
            }
            // A press stays with its first route, even if the filter changes or sees a copy.
            if (route.released) return accepting
            if (route.up || (down && event.repeatCount <= route.repeat)) return true
            if (down) route.repeat = event.repeatCount else route.up = true
        }

        val args = mutableMapOf<String, Any>(
            "generation" to generation, "type" to "key", "device" to event.deviceId,
            "keyCode" to event.keyCode, "scanCode" to event.scanCode, "metaState" to event.metaState,
            "repeat" to event.repeatCount, "down" to down,
        )
        val codePoint = event.unicodeChar
        if (codePoint > 0 && Character.isValidCodePoint(codePoint) && !Character.isISOControl(codePoint)) {
            args["character"] = String(Character.toChars(codePoint))
        }
        // Enqueue the primitive payload synchronously; never wait for a Dart reply in onKeyEvent.
        channel.invokeMethod("input", args)
        return true
    }

    private fun isLocalKey(keyCode: Int): Boolean = when (keyCode) {
        KeyEvent.KEYCODE_UNKNOWN, KeyEvent.KEYCODE_POWER, KeyEvent.KEYCODE_SLEEP,
        KeyEvent.KEYCODE_WAKEUP, KeyEvent.KEYCODE_SOFT_SLEEP, KeyEvent.KEYCODE_VOLUME_UP,
        KeyEvent.KEYCODE_VOLUME_DOWN, KeyEvent.KEYCODE_VOLUME_MUTE, KeyEvent.KEYCODE_MUTE,
        KeyEvent.KEYCODE_TV_POWER, KeyEvent.KEYCODE_STB_POWER, KeyEvent.KEYCODE_AVR_POWER,
        KeyEvent.KEYCODE_HOME, KeyEvent.KEYCODE_BACK, KeyEvent.KEYCODE_APP_SWITCH,
        KeyEvent.KEYCODE_RECENT_APPS, KeyEvent.KEYCODE_SETTINGS, KeyEvent.KEYCODE_SCREENSHOT,
        KeyEvent.KEYCODE_ASSIST, KeyEvent.KEYCODE_VOICE_ASSIST, KeyEvent.KEYCODE_ALL_APPS,
        KeyEvent.KEYCODE_CALL, KeyEvent.KEYCODE_ENDCALL, KeyEvent.KEYCODE_HEADSETHOOK,
        KeyEvent.KEYCODE_CAMERA, KeyEvent.KEYCODE_FOCUS, KeyEvent.KEYCODE_NOTIFICATION,
        KeyEvent.KEYCODE_BRIGHTNESS_UP, KeyEvent.KEYCODE_BRIGHTNESS_DOWN,
        KeyEvent.KEYCODE_KEYBOARD_BACKLIGHT_UP, KeyEvent.KEYCODE_KEYBOARD_BACKLIGHT_DOWN,
        KeyEvent.KEYCODE_KEYBOARD_BACKLIGHT_TOGGLE, KeyEvent.KEYCODE_LANGUAGE_SWITCH,
        KeyEvent.KEYCODE_SYSTEM_NAVIGATION_UP, KeyEvent.KEYCODE_SYSTEM_NAVIGATION_DOWN,
        KeyEvent.KEYCODE_SYSTEM_NAVIGATION_LEFT, KeyEvent.KEYCODE_SYSTEM_NAVIGATION_RIGHT,
        KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, KeyEvent.KEYCODE_MEDIA_PLAY, KeyEvent.KEYCODE_MEDIA_PAUSE,
        KeyEvent.KEYCODE_MEDIA_NEXT, KeyEvent.KEYCODE_MEDIA_PREVIOUS, KeyEvent.KEYCODE_MEDIA_STOP,
        KeyEvent.KEYCODE_MEDIA_REWIND, KeyEvent.KEYCODE_MEDIA_FAST_FORWARD, KeyEvent.KEYCODE_MEDIA_RECORD,
        KeyEvent.KEYCODE_MEDIA_SKIP_FORWARD, KeyEvent.KEYCODE_MEDIA_SKIP_BACKWARD,
        KeyEvent.KEYCODE_MEDIA_STEP_FORWARD, KeyEvent.KEYCODE_MEDIA_STEP_BACKWARD,
        KeyEvent.KEYCODE_MEDIA_EJECT, KeyEvent.KEYCODE_MEDIA_CLOSE, KeyEvent.KEYCODE_MEDIA_AUDIO_TRACK -> true
        else -> false
    }

    @RequiresApi(Build.VERSION_CODES.O)
    private fun updatePointer() {
        if (!accepting || !capturePointer || !hasPointerDevice()) {
            stopPointer()
            return
        }
        if (pointerTarget != null || awaitingPointerRelease) return
        val view = activity.findViewById<FlutterView>(FlutterActivity.FLUTTER_VIEW_ID) ?: return
        if (!view.hasWindowFocus() || (!view.hasFocus() && !view.requestFocus())) return
        view.setOnCapturedPointerListener { _, event -> onCapturedMotion(event) }
        pointerTarget = view
        view.requestPointerCapture()
    }

    @RequiresApi(Build.VERSION_CODES.O)
    private fun hasPointerDevice(): Boolean = InputDevice.getDeviceIds().any { id ->
        val device = InputDevice.getDevice(id) ?: return@any false
        // Some touchscreens advertise mouse as well; don't capture solely on their account.
        !device.isVirtual &&
            (!device.supportsSource(InputDevice.SOURCE_TOUCHSCREEN) ||
                activity.packageManager.hasSystemFeature("org.chromium.arc.device_management")) &&
            (device.supportsSource(InputDevice.SOURCE_MOUSE) ||
                device.supportsSource(InputDevice.SOURCE_MOUSE_RELATIVE) ||
                device.supportsSource(InputDevice.SOURCE_TOUCHPAD))
    }

    @RequiresApi(Build.VERSION_CODES.O)
    private fun stopPointer() {
        val view = pointerTarget ?: return
        pointerTarget = null
        awaitingPointerRelease = captureGeneration != null
        view.setOnCapturedPointerListener(null)
        view.releasePointerCapture()
    }

    @RequiresApi(Build.VERSION_CODES.O)
    fun onPointerCaptureChanged(captured: Boolean) {
        if (captured) {
            if (pointerTarget == null || !accepting || !capturePointer) {
                // A canceled request may still complete; never publish it as acquired.
                awaitingPointerRelease = true
                activity.findViewById<FlutterView>(FlutterActivity.FLUTTER_VIEW_ID)?.releasePointerCapture()
            } else if (captureGeneration == null) {
                captureGeneration = generation
                channel.invokeMethod("captureChanged", mapOf("generation" to generation, "captured" to true))
            }
        } else {
            captureGeneration?.let { ownerGeneration ->
                for (device in pressedButtons.keys.toList()) setButtons(ownerGeneration, device, 0)
                captureGeneration = null
                channel.invokeMethod("captureChanged", mapOf("generation" to ownerGeneration, "captured" to false))
            }
            pointerTarget?.setOnCapturedPointerListener(null)
            pointerTarget = null
            val releasedByUs = awaitingPointerRelease
            awaitingPointerRelease = false
            if (releasedByUs && accepting && capturePointer) updatePointer()
        }
    }

    @RequiresApi(Build.VERSION_CODES.O)
    private fun onCapturedMotion(event: MotionEvent): Boolean {
        val ownerGeneration = captureGeneration ?: return false
        if (!accepting || !capturePointer || ownerGeneration != generation) return false
        val relativeMouse = event.isFromSource(InputDevice.SOURCE_MOUSE_RELATIVE)
        if (!relativeMouse && !event.isFromSource(InputDevice.SOURCE_MOUSE) &&
            !event.isFromSource(InputDevice.SOURCE_TOUCHPAD)) return false

        val device = event.deviceId
        val oldButtons = pressedButtons[device] ?: 0
        when (event.actionMasked) {
            MotionEvent.ACTION_MOVE, MotionEvent.ACTION_HOVER_MOVE -> {
                val x = if (relativeMouse) MotionEvent.AXIS_X else MotionEvent.AXIS_RELATIVE_X
                val y = if (relativeMouse) MotionEvent.AXIS_Y else MotionEvent.AXIS_RELATIVE_Y
                var dx = event.getAxisValue(x).toDouble()
                var dy = event.getAxisValue(y).toDouble()
                for (i in 0 until event.historySize) {
                    dx += event.getHistoricalAxisValue(x, i)
                    dy += event.getHistoricalAxisValue(y, i)
                }
                if (dx != 0.0 || dy != 0.0) {
                    channel.invokeMethod("input", mapOf(
                        "generation" to ownerGeneration, "type" to "move", "device" to device,
                        "dx" to dx, "dy" to dy,
                    ))
                }
            }
            MotionEvent.ACTION_SCROLL -> {
                val dx = event.getAxisValue(MotionEvent.AXIS_HSCROLL).toDouble()
                val dy = event.getAxisValue(MotionEvent.AXIS_VSCROLL).toDouble()
                if (dx != 0.0 || dy != 0.0) {
                    channel.invokeMethod("input", mapOf(
                        "generation" to ownerGeneration, "type" to "wheel", "device" to device,
                        "dx" to dx, "dy" to dy,
                    ))
                }
            }
            MotionEvent.ACTION_BUTTON_PRESS -> setButtons(ownerGeneration, device, oldButtons or event.actionButton)
            MotionEvent.ACTION_BUTTON_RELEASE -> setButtons(ownerGeneration, device, oldButtons and event.actionButton.inv())
            MotionEvent.ACTION_DOWN -> {
                val buttons = event.buttonState
                setButtons(ownerGeneration, device, oldButtons or
                    if (buttons != 0) buttons else MotionEvent.BUTTON_PRIMARY)
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> setButtons(ownerGeneration, device, 0)
            else -> return false
        }
        return true
    }

    private fun setButtons(ownerGeneration: Long, device: Int, buttons: Int) {
        val changed = (pressedButtons[device] ?: 0) xor buttons
        if (buttons == 0) pressedButtons.remove(device) else pressedButtons[device] = buttons
        for ((mask, name) in pointerButtons) {
            if (changed and mask == 0) continue
            channel.invokeMethod("input", mapOf(
                "generation" to ownerGeneration, "device" to device, "button" to name,
                "type" to if (buttons and mask != 0) "down" else "up",
            ))
        }
    }

    override fun onInputDeviceAdded(deviceId: Int) = refresh()

    override fun onInputDeviceChanged(deviceId: Int) = refresh()

    override fun onInputDeviceRemoved(deviceId: Int) {
        if (accepting) releaseInput(deviceId) else keys.keys.removeAll { it.device == deviceId }
        refresh()
    }

    private companion object {
        val pointerButtons = mapOf(
            MotionEvent.BUTTON_PRIMARY to "left", MotionEvent.BUTTON_SECONDARY to "right",
            MotionEvent.BUTTON_TERTIARY to "wheel", MotionEvent.BUTTON_BACK to "back",
            MotionEvent.BUTTON_FORWARD to "forward",
        )
    }
}
