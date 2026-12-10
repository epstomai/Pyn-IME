package com.pyn.ime

import android.os.Handler
import android.os.Looper
import android.os.SystemClock

/**
 * Auto-repeat for a held key (Backspace): starts after [initialDelayMs], speeds up the longer the
 * key is held, and after [WORD_MODE_AFTER_MS] asks for word-sized steps. [stop] ends it at once.
 */
class KeyRepeater(private val onRepeat: (byWord: Boolean) -> Unit) {
    private val handler = Handler(Looper.getMainLooper())
    private var active = false
    private var count = 0
    private var startedAt = 0L
    var initialDelayMs = 400L

    private val tick = object : Runnable {
        override fun run() {
            if (!active) return
            count++
            val byWord = wordMode && SystemClock.uptimeMillis() - startedAt >= WORD_MODE_AFTER_MS
            onRepeat(byWord)
            if (active) handler.postDelayed(this, if (byWord) WORD_INTERVAL_MS else charInterval())
        }
    }

    fun start() {
        stop()
        active = true
        count = 0
        startedAt = SystemClock.uptimeMillis()
        handler.postDelayed(tick, initialDelayMs)
    }

    fun stop() {
        active = false
        handler.removeCallbacks(tick)
    }

    /** 90 ms between repeats at first, down to 28 ms after about a dozen. */
    private fun charInterval(): Long = (90L - count * 6L).coerceAtLeast(28L)

    companion object {
        /** Setting "按住删除键时整词删除": a long hold moves on to whole words. */
        @Volatile
        var wordMode = true
        const val WORD_MODE_AFTER_MS = 2500L
        private const val WORD_INTERVAL_MS = 180L
    }
}
