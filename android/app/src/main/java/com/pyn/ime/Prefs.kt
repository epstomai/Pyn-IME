package com.pyn.ime

import android.content.Context
import android.content.SharedPreferences
import org.json.JSONArray
import org.json.JSONObject
import java.util.TimeZone

class Prefs(context: Context) {
    private val sp: SharedPreferences =
        context.applicationContext.getSharedPreferences("pyn_ime_prefs", Context.MODE_PRIVATE)

    var useReranker: Boolean
        get() = sp.getBoolean("use_reranker", true)
        set(value) = sp.edit().putBoolean("use_reranker", value).apply()

    /** "使用已学词": learned words affect candidates at all. */
    var learningEnabled: Boolean
        get() = sp.getBoolean("learning_enabled", true)
        set(value) = sp.edit().putBoolean("learning_enabled", value).apply()

    /** "暂停记录新词": learned words keep working, nothing new is recorded. */
    var learningPaused: Boolean
        get() = sp.getBoolean("learning_paused", false)
        set(value) = sp.edit().putBoolean("learning_paused", value).apply()

    var csAiBoost: Boolean
        get() = sp.getBoolean("cs_ai_boost", false)
        set(value) = sp.edit().putBoolean("cs_ai_boost", value).apply()

    var chinesePunct: Boolean
        get() = sp.getBoolean("chinese_punct", true)
        set(value) = sp.edit().putBoolean("chinese_punct", value).apply()

    /** Enabled fuzzy-pinyin rule ids (see [NativeEngine.fuzzyRules]). */
    var fuzzyRules: Set<String>
        get() = sp.getStringSet("fuzzy_rules", null)?.toSet() ?: emptySet()
        set(value) = sp.edit().putStringSet("fuzzy_rules", value.toSet()).apply()

    var typoCorrection: Boolean
        get() = sp.getBoolean("typo_correction", false)
        set(value) = sp.edit().putBoolean("typo_correction", value).apply()

    /** Built-in quick input: rq / sj / xq (date, time, weekday) and v + digits. */
    var quickInput: Boolean
        get() = sp.getBoolean("quick_input", true)
        set(value) = sp.edit().putBoolean("quick_input", value).apply()

    var customPhrasesEnabled: Boolean
        get() = sp.getBoolean("custom_phrases", true)
        set(value) = sp.edit().putBoolean("custom_phrases", value).apply()

    /** Next-word suggestions after a commit. */
    var predictNext: Boolean
        get() = sp.getBoolean("predict_next", true)
        set(value) = sp.edit().putBoolean("predict_next", value).apply()

    /** Capitalise English sentences as the text field asks (`getCursorCapsMode`). */
    var autoCapitalize: Boolean
        get() = sp.getBoolean("auto_capitalize", true)
        set(value) = sp.edit().putBoolean("auto_capitalize", value).apply()

    /** Chinese / English mode last chosen in an ordinary text field. */
    var lastChineseMode: Boolean
        get() = sp.getBoolean("last_mode_chinese", true)
        set(value) = sp.edit().putBoolean("last_mode_chinese", value).apply()

    var hapticEnabled: Boolean
        get() = sp.getBoolean("haptic_enabled", true)
        set(value) = sp.edit().putBoolean("haptic_enabled", value).apply()

    /** 0 = system keyboard haptics, 1..4 = fixed vibration strength (see [KeyFeedback]). */
    var vibrationLevel: Int
        get() = sp.getInt("vibration_level", 0)
        set(value) = sp.edit().putInt("vibration_level", value).apply()

    var soundEnabled: Boolean
        get() = sp.getBoolean("sound_enabled", false)
        set(value) = sp.edit().putBoolean("sound_enabled", value).apply()

    /** Key click volume, 0..100. */
    var soundVolume: Int
        get() = sp.getInt("sound_volume", 50)
        set(value) = sp.edit().putInt("sound_volume", value).apply()

    /** Delay before a held key shows its alternate symbol / starts repeating, in ms. */
    var longPressDelayMs: Int
        get() = sp.getInt("long_press_ms", 300).coerceIn(LONG_PRESS_MIN_MS, LONG_PRESS_MAX_MS)
        set(value) = sp.edit().putInt("long_press_ms", value).apply()

    /** Holding Backspace moves on to deleting whole words after a while. */
    var backspaceByWord: Boolean
        get() = sp.getBoolean("backspace_by_word", true)
        set(value) = sp.edit().putBoolean("backspace_by_word", value).apply()

    var keyPreviewEnabled: Boolean
        get() = sp.getBoolean("key_preview_enabled", true)
        set(value) = sp.edit().putBoolean("key_preview_enabled", value).apply()

    /** Keyboard height in percent of the default (landscape is lowered further on top). */
    var keyboardHeightPercent: Int
        get() = sp.getInt(KEY_KEYBOARD_HEIGHT, 100)
        set(value) = sp.edit().putInt(KEY_KEYBOARD_HEIGHT, value).apply()

    /** Keep recently copied text for the clipboard panel (only read while the keyboard shows). */
    var clipboardHistoryEnabled: Boolean
        get() = sp.getBoolean("clipboard_history", false)
        set(value) = sp.edit().putBoolean("clipboard_history", value).apply()

    /** Most recently used emoji first. */
    var recentEmojis: List<String>
        get() = (sp.getString("recent_emojis", "") ?: "").split(' ').filter { it.isNotEmpty() }
        set(value) = sp.edit().putString("recent_emojis", value.joinToString(" ")).apply()

    /** Opaque ARGB keyboard accent; 0 keeps the built-in default blue. */
    var accentColor: Int
        get() = sp.getInt(KEY_ACCENT_COLOR, 0)
        set(value) = sp.edit().putInt(KEY_ACCENT_COLOR, value).apply()

    fun registerListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) =
        sp.registerOnSharedPreferenceChangeListener(listener)

    fun unregisterListener(listener: SharedPreferences.OnSharedPreferenceChangeListener) =
        sp.unregisterOnSharedPreferenceChangeListener(listener)

    companion object {
        const val KEY_ACCENT_COLOR = "accent_color"
        const val KEY_KEYBOARD_HEIGHT = "keyboard_height_pct"
        const val LONG_PRESS_MIN_MS = 200
        const val LONG_PRESS_MAX_MS = 800

        /**
         * Set by the IME while the focused field is private (a password field, or the app asked
         * for IME_FLAG_NO_PERSONALIZED_LEARNING, e.g. incognito tabs): learned words still work,
         * but nothing is recorded and no text is read around the caret, without touching the
         * user's own settings.
         */
        @Volatile
        var privateFieldActive: Boolean = false
    }

    /** Engine settings as the JSON read by `nativeApplySettings`. */
    fun engineSettingsJson(): String = JSONObject()
        .put("use_reranker", useReranker)
        .put("learning_enabled", learningEnabled)
        .put("learning_paused", learningPaused || privateFieldActive)
        .put("cs_ai_boost", csAiBoost)
        .put("chinese_punct", chinesePunct)
        .put("fuzzy_rules", JSONArray(fuzzyRules.sorted()))
        .put("typo_correction", typoCorrection)
        .put("quick_input", quickInput)
        .put("custom_phrases", customPhrasesEnabled)
        .put("predict_next", predictNext)
        .put("tz_offset_minutes", TimeZone.getDefault().getOffset(System.currentTimeMillis()) / 60_000)
        .toString()

    fun syncToEngine() {
        if (NativeEngine.isReady()) NativeEngine.applySettings(engineSettingsJson())
    }
}
