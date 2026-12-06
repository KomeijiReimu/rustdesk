package com.carriez.flutter_hbb

import android.accessibilityservice.AccessibilityService
import android.content.Intent
import android.view.KeyEvent
import android.view.accessibility.AccessibilityEvent

/** Optional pre-36.1 keyboard filter for an outgoing session, not the controlled-device service. */
class HardwareKeyboardService : AccessibilityService() {
    companion object {
        // Accessibility, Activity and the Flutter platform channel all dispatch on the main looper.
        internal var owner: HardwareInput? = null
        private var connectedService: HardwareKeyboardService? = null
        internal val connected get() = connectedService != null
    }

    override fun onServiceConnected() {
        super.onServiceConnected()
        connectedService = this
    }

    override fun onKeyEvent(event: KeyEvent): Boolean =
        connectedService === this && owner?.onAccessibilityKey(event) == true

    override fun onAccessibilityEvent(event: AccessibilityEvent?) = Unit

    override fun onInterrupt() = Unit

    override fun onUnbind(intent: Intent?): Boolean {
        if (connectedService === this) connectedService = null
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        if (connectedService === this) connectedService = null
        super.onDestroy()
    }
}
