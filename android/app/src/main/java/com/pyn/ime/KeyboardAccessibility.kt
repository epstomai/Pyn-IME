package com.pyn.ime

import android.graphics.Rect
import android.graphics.RectF
import android.os.Build
import android.os.Bundle
import android.view.MotionEvent
import android.view.View
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityManager
import android.view.accessibility.AccessibilityNodeInfo
import android.view.accessibility.AccessibilityNodeProvider

/** A view that draws its keys (or candidates) itself and exposes them to accessibility services. */
interface VirtualKeyHost {
    fun virtualKeyCount(): Int
    /** Bounds of item [index] in the host view; false when it is not shown. */
    fun virtualKeyBounds(index: Int, out: RectF): Boolean
    fun virtualKeyDescription(index: Int): CharSequence
    /** Activates item [index] as a tap would. */
    fun performVirtualKey(index: Int)
}

/**
 * TalkBack support for canvas-drawn keys: every key is a virtual node with a spoken label.
 * Touch exploration announces the key under the finger; lifting the finger over it types it
 * (as on the AOSP keyboard), and double-tapping a focused key types it as well.
 */
class KeyboardAccessibility(
    private val host: View,
    private val keys: VirtualKeyHost,
    /** Lift-to-type on keyboards; lists such as the candidate strip only announce while exploring. */
    private val liftToType: Boolean = true
) : View.AccessibilityDelegate() {

    private val am: AccessibilityManager? = host.context.getSystemService(AccessibilityManager::class.java)
    private var hoveredKey = NO_KEY
    private var focusedKey = NO_KEY
    private val tmpRectF = RectF()
    private val tmpRect = Rect()
    private val loc = IntArray(2)

    private val provider = object : AccessibilityNodeProvider() {
        override fun createAccessibilityNodeInfo(virtualViewId: Int): AccessibilityNodeInfo? =
            if (virtualViewId == View.NO_ID) hostNode() else keyNode(virtualViewId)

        override fun performAction(virtualViewId: Int, action: Int, arguments: Bundle?): Boolean =
            if (virtualViewId == View.NO_ID) {
                host.performAccessibilityAction(action, arguments)
            } else {
                performKeyAction(virtualViewId, action)
            }
    }

    init {
        host.importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_YES
    }

    override fun getAccessibilityNodeProvider(host: View): AccessibilityNodeProvider = provider

    private fun isTouchExploring(): Boolean {
        val manager = am ?: return false
        return manager.isEnabled && manager.isTouchExplorationEnabled
    }

    /** Call from the host's `dispatchHoverEvent`; true when the event was handled here. */
    fun dispatchHoverEvent(event: MotionEvent): Boolean {
        if (!isTouchExploring()) return false
        when (event.actionMasked) {
            MotionEvent.ACTION_HOVER_ENTER, MotionEvent.ACTION_HOVER_MOVE -> setHovered(keyAt(event.x, event.y))
            MotionEvent.ACTION_HOVER_EXIT -> {
                val key = keyAt(event.x, event.y)
                // Lift-to-type: the finger left the screen over the key it was exploring.
                if (liftToType && key != NO_KEY && key == hoveredKey) keys.performVirtualKey(key)
                setHovered(NO_KEY)
            }
            else -> return false
        }
        return true
    }

    /** Keys changed (layout, labels): accessibility services re-read them. */
    fun invalidateKeys() {
        if (am?.isEnabled != true) return
        val parent = host.parent ?: return
        val event = newEvent(AccessibilityEvent.TYPE_WINDOW_CONTENT_CHANGED)
        event.contentChangeTypes = AccessibilityEvent.CONTENT_CHANGE_TYPE_SUBTREE
        event.setSource(host)
        parent.requestSendAccessibilityEvent(host, event)
    }

    private fun keyAt(x: Float, y: Float): Int {
        for (i in 0 until keys.virtualKeyCount()) {
            if (keys.virtualKeyBounds(i, tmpRectF) && tmpRectF.contains(x, y)) return i
        }
        return NO_KEY
    }

    private fun setHovered(key: Int) {
        if (key == hoveredKey) return
        val previous = hoveredKey
        hoveredKey = key
        if (key != NO_KEY) sendKeyEvent(key, AccessibilityEvent.TYPE_VIEW_HOVER_ENTER)
        if (previous != NO_KEY) sendKeyEvent(previous, AccessibilityEvent.TYPE_VIEW_HOVER_EXIT)
    }

    private fun performKeyAction(key: Int, action: Int): Boolean = when (action) {
        AccessibilityNodeInfo.ACTION_CLICK -> {
            keys.performVirtualKey(key)
            sendKeyEvent(key, AccessibilityEvent.TYPE_VIEW_CLICKED)
            true
        }
        AccessibilityNodeInfo.ACTION_ACCESSIBILITY_FOCUS -> {
            if (focusedKey != key) {
                val previous = focusedKey
                focusedKey = key
                if (previous != NO_KEY) {
                    sendKeyEvent(previous, AccessibilityEvent.TYPE_VIEW_ACCESSIBILITY_FOCUS_CLEARED)
                }
                host.invalidate()
                sendKeyEvent(key, AccessibilityEvent.TYPE_VIEW_ACCESSIBILITY_FOCUSED)
            }
            true
        }
        AccessibilityNodeInfo.ACTION_CLEAR_ACCESSIBILITY_FOCUS -> {
            if (focusedKey == key) {
                focusedKey = NO_KEY
                host.invalidate()
                sendKeyEvent(key, AccessibilityEvent.TYPE_VIEW_ACCESSIBILITY_FOCUS_CLEARED)
            }
            true
        }
        else -> false
    }

    private fun hostNode(): AccessibilityNodeInfo {
        val info = newNode(null)
        host.onInitializeAccessibilityNodeInfo(info)
        for (i in 0 until keys.virtualKeyCount()) {
            if (keys.virtualKeyBounds(i, tmpRectF)) info.addChild(host, i)
        }
        return info
    }

    private fun keyNode(key: Int): AccessibilityNodeInfo? {
        if (key < 0 || key >= keys.virtualKeyCount() || !keys.virtualKeyBounds(key, tmpRectF)) return null
        val info = newNode(key)
        info.packageName = host.context.packageName
        info.className = KEY_CLASS_NAME
        info.contentDescription = keys.virtualKeyDescription(key)
        info.setParent(host)
        info.setSource(host, key)
        tmpRectF.roundOut(tmpRect)
        host.getLocationOnScreen(loc)
        tmpRect.offset(loc[0], loc[1])
        info.setBoundsInScreen(tmpRect)
        info.isEnabled = true
        info.isFocusable = true
        info.isClickable = true
        info.isVisibleToUser = true
        info.addAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_CLICK)
        if (focusedKey == key) {
            info.isAccessibilityFocused = true
            info.addAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_CLEAR_ACCESSIBILITY_FOCUS)
        } else {
            info.addAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_ACCESSIBILITY_FOCUS)
        }
        return info
    }

    private fun sendKeyEvent(key: Int, type: Int) {
        if (am?.isEnabled != true) return
        val parent = host.parent ?: return
        val event = newEvent(type)
        event.packageName = host.context.packageName
        event.className = KEY_CLASS_NAME
        event.contentDescription = keys.virtualKeyDescription(key)
        event.isEnabled = true
        event.setSource(host, key)
        parent.requestSendAccessibilityEvent(host, event)
    }

    private fun newNode(key: Int?): AccessibilityNodeInfo =
        if (Build.VERSION.SDK_INT >= 30) {
            if (key == null) AccessibilityNodeInfo(host) else AccessibilityNodeInfo(host, key)
        } else {
            obtainNode(host, key)
        }

    private fun newEvent(type: Int): AccessibilityEvent =
        if (Build.VERSION.SDK_INT >= 30) AccessibilityEvent(type) else obtainEvent(type)

    companion object {
        private const val NO_KEY = -1
        /** TalkBack treats nodes of this class as keyboard keys. */
        private const val KEY_CLASS_NAME = "android.inputmethodservice.Keyboard\$Key"

        @Suppress("DEPRECATION")
        private fun obtainNode(host: View, key: Int?): AccessibilityNodeInfo =
            if (key == null) AccessibilityNodeInfo.obtain(host) else AccessibilityNodeInfo.obtain(host, key)

        @Suppress("DEPRECATION")
        private fun obtainEvent(type: Int): AccessibilityEvent = AccessibilityEvent.obtain(type)
    }
}
