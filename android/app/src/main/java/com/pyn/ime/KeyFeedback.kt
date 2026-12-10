package com.pyn.ime

import android.content.Context
import android.media.AudioManager
import android.os.Build
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.view.HapticFeedbackConstants
import android.view.View

/** Key press vibration and click sound, configured from [Prefs]. */
class KeyFeedback(context: Context) {

    enum class Sound { STANDARD, DELETE, SPACE, RETURN }

    private val audio: AudioManager? = context.getSystemService(AudioManager::class.java)
    private val vibrator: Vibrator? = if (Build.VERSION.SDK_INT >= 31) {
        context.getSystemService(VibratorManager::class.java)?.defaultVibrator
    } else {
        legacyVibrator(context)
    }

    var hapticEnabled = true
    /** 0 follows the system keyboard haptics; 1..4 are fixed vibration lengths. */
    var vibrationLevel = 0
    var soundEnabled = false
    /** 0..100 */
    var soundVolume = 50

    fun load(prefs: Prefs) {
        hapticEnabled = prefs.hapticEnabled
        vibrationLevel = prefs.vibrationLevel
        soundEnabled = prefs.soundEnabled
        soundVolume = prefs.soundVolume
    }

    fun keyDown(view: View, sound: Sound = Sound.STANDARD) {
        if (hapticEnabled) vibrate(view, HapticFeedbackConstants.KEYBOARD_TAP)
        if (soundEnabled) playClick(sound)
    }

    fun longPress(view: View) {
        if (hapticEnabled) vibrate(view, HapticFeedbackConstants.LONG_PRESS)
    }

    private fun vibrate(view: View, systemConstant: Int) {
        val ms = VIBRATION_MS.getOrNull(vibrationLevel) ?: 0L
        val vib = vibrator
        if (ms <= 0L || vib == null || !vib.hasVibrator()) {
            view.performHapticFeedback(systemConstant)
        } else {
            vib.vibrate(VibrationEffect.createOneShot(ms, VibrationEffect.DEFAULT_AMPLITUDE))
        }
    }

    private fun playClick(sound: Sound) {
        val am = audio ?: return
        if (am.ringerMode != AudioManager.RINGER_MODE_NORMAL) return
        val fx = when (sound) {
            Sound.STANDARD -> AudioManager.FX_KEYPRESS_STANDARD
            Sound.DELETE -> AudioManager.FX_KEYPRESS_DELETE
            Sound.SPACE -> AudioManager.FX_KEYPRESS_SPACEBAR
            Sound.RETURN -> AudioManager.FX_KEYPRESS_RETURN
        }
        am.playSoundEffect(fx, soundVolume.coerceIn(0, 100) / 100f)
    }

    companion object {
        /** Vibration length per level; level 0 uses the system's keyboard haptic. */
        private val VIBRATION_MS = longArrayOf(0L, 8L, 15L, 25L, 40L)
        val VIBRATION_LABELS = listOf("跟随系统", "轻", "中", "强", "很强")

        @Suppress("DEPRECATION")
        private fun legacyVibrator(context: Context): Vibrator? =
            context.getSystemService(Vibrator::class.java)
    }
}
