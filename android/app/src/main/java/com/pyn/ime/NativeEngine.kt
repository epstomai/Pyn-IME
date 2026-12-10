package com.pyn.ime

import android.util.Log
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

data class InitResult(
    val ok: Boolean,
    val loadMs: Float,
    val rerankerLoaded: Boolean,
    val error: String?
)

data class ActionResult(
    val action: String,
    val commitText: String?,
    val undoPrevious: Boolean,
    val composing: Boolean,
    val isChinese: Boolean,
    val inlinePreedit: String,
    val panelPreedit: String,
    val candidates: List<String>,
    val singleCharMode: Boolean,
    val latencyMs: Float,
    /** Next-word suggestions after a commit. */
    val predictions: List<String> = emptyList(),
    /** Set when the engine failed; the action is then a plain pass-through. */
    val error: String? = null
)

data class EngineStats(
    val ready: Boolean,
    val rerankerLoaded: Boolean,
    val useReranker: Boolean,
    val learningEnabled: Boolean,
    val recordingPaused: Boolean,
    val csAiBoost: Boolean,
    val totalSteps: Long,
    val activeVocabWords: Int,
    val activeOovWords: Int,
    val activeEnglishWords: Int,
    val stagedWords: Int,
    val activeBigrams: Int,
    val lastLatencyMs: Float,
    val customPhrases: Int,
    /** Set when the saved dictionary could not be read cleanly at startup (it was set aside). */
    val userDictWarning: String?
)

data class UserWord(
    val text: String,
    /** Space-separated syllables for Chinese words, empty for English. */
    val pinyin: String,
    /** `phrase`, `new_word` or `english`. */
    val kind: String,
    val count: Float,
    val active: Boolean
)

data class UserWordPage(val total: Int, val items: List<UserWord>)

/** Outcome of clearing / exporting / importing the user dictionary. */
data class DictResult(
    val ok: Boolean,
    val error: String?,
    /** `unsupported` (this engine build cannot do it yet) or `not_ready` (model not loaded). */
    val errorKind: String?,
    /** Where a clear backed the old dictionary up. */
    val backup: String?,
    val added: Int,
    val merged: Int,
    val skipped: Int
)

/**
 * JNI bridge to `libpyn_ime.so`. Every call is safe even when the library failed to load or the
 * engine hit an internal error: results then degrade to "not ready" or a plain pass-through.
 */
object NativeEngine {
    private const val TAG = "PynNativeEngine"

    const val KEY_BACKSPACE = 0
    const val KEY_SPACE = 1
    const val KEY_ENTER = 2
    const val KEY_ESCAPE = 3
    const val KEY_APOSTROPHE = 4
    const val KEY_TOGGLE_SINGLE_CHAR = 5

    /** False when `libpyn_ime.so` could not be loaded (broken install). */
    val libraryLoaded: Boolean = try {
        System.loadLibrary("pyn_ime")
        true
    } catch (t: Throwable) {
        Log.e(TAG, "failed to load libpyn_ime.so", t)
        false
    }

    private val PASS_THROUGH = ActionResult(
        action = "pass_through",
        commitText = null,
        undoPrevious = false,
        composing = false,
        isChinese = true,
        inlinePreedit = "",
        panelPreedit = "",
        candidates = emptyList(),
        singleCharMode = false,
        latencyMs = 0f
    )

    private val DEFAULT_FUZZY_RULES = listOf(
        "z_zh" to "z = zh", "c_ch" to "c = ch", "s_sh" to "s = sh", "n_l" to "n = l",
        "f_h" to "f = h", "r_l" to "r = l", "an_ang" to "an = ang", "en_eng" to "en = eng",
        "in_ing" to "in = ing", "ian_iang" to "ian = iang", "uan_uang" to "uan = uang"
    )

    private external fun nativeInit(modelPath: String, rerankerPath: String, userDictPath: String): String?
    private external fun nativeIsReady(): Boolean
    private external fun nativeApplySettings(settingsJson: String): Boolean
    private external fun nativeSetMode(isChinese: Boolean, contextBefore: String): String?
    private external fun nativeHandleChar(
        codePoint: Int,
        isUpper: Boolean,
        contextBefore: String,
        decode: Boolean
    ): String?
    private external fun nativeHandleDigit(codePoint: Int, contextBefore: String): String?
    private external fun nativeHandleKey(keyKind: Int, contextBefore: String): String?
    private external fun nativePickCandidate(index: Int, contextBefore: String): String?
    private external fun nativeCommitRaw(): String?
    private external fun nativeCommitWithSuffix(suffix: String, contextBefore: String): String?
    private external fun nativeCurrentState(contextBefore: String): String?
    private external fun nativeResetSession()
    private external fun nativePredictNext(context: String, limit: Int): String?
    private external fun nativeSaveUserDict(): Boolean
    private external fun nativeStats(): String?
    private external fun nativeLoadCustomPhrases(path: String): String?
    private external fun nativeListUserWords(query: String, offset: Int, limit: Int): String?
    private external fun nativeForgetUserWord(text: String): Int
    private external fun nativeClearUserDict(): String?
    private external fun nativeExportUserDict(path: String): String?
    private external fun nativeImportUserDict(path: String): String?
    private external fun nativeFuzzyRules(): String?

    fun init(modelPath: String, rerankerPath: String, userDictPath: String): InitResult {
        if (!libraryLoaded) return InitResult(false, 0f, false, "输入法组件加载失败，请重新安装")
        val obj = parse(nativeInit(modelPath, rerankerPath, userDictPath))
            ?: return InitResult(false, 0f, false, "引擎没有返回结果")
        return InitResult(
            ok = obj.optBoolean("ok", false),
            loadMs = obj.optDouble("load_ms", 0.0).toFloat(),
            rerankerLoaded = obj.optBoolean("reranker_loaded", false),
            error = obj.optString("error", "").ifEmpty { null }
        )
    }

    fun isReady(): Boolean = libraryLoaded && nativeIsReady()

    /** Applies [Prefs.engineSettingsJson]; false when no engine is loaded. */
    fun applySettings(settingsJson: String): Boolean = libraryLoaded && nativeApplySettings(settingsJson)

    fun setMode(isChinese: Boolean, contextBefore: String): ActionResult =
        action { nativeSetMode(isChinese, contextBefore) }

    /** [decode] = false only extends the keys; the engine refreshes candidates before they are used. */
    fun handleChar(ch: Char, isUpper: Boolean, contextBefore: String, decode: Boolean = true): ActionResult =
        action { nativeHandleChar(ch.code, isUpper, contextBefore, decode) }

    /** A digit while composing: `v` + digits keeps composing, otherwise commit + digit. */
    fun handleDigit(digit: Char, contextBefore: String): ActionResult =
        action { nativeHandleDigit(digit.code, contextBefore) }

    fun handleKey(keyKind: Int, contextBefore: String): ActionResult =
        action { nativeHandleKey(keyKind, contextBefore) }

    fun pickCandidate(index: Int, contextBefore: String): ActionResult =
        action { nativePickCandidate(index, contextBefore) }

    fun commitRaw(): ActionResult = action { nativeCommitRaw() }

    fun commitWithSuffix(suffix: String, contextBefore: String): ActionResult =
        action { nativeCommitWithSuffix(suffix, contextBefore) }

    /** The engine's current composition (to redraw a recreated keyboard). */
    fun currentState(contextBefore: String): ActionResult = action { nativeCurrentState(contextBefore) }

    fun resetSession() {
        if (libraryLoaded) nativeResetSession()
    }

    /** Next-word suggestions for the text before the caret (empty when there are none). */
    fun predictNext(context: String, limit: Int = 8): List<String> {
        if (!libraryLoaded) return emptyList()
        val raw = nativePredictNext(context, limit) ?: return emptyList()
        return try {
            val arr = JSONArray(raw)
            List(arr.length()) { arr.optString(it, "") }.filter { it.isNotBlank() }
        } catch (e: JSONException) {
            emptyList()
        }
    }

    /** Writes the learned words if they changed (the file write runs on the calling thread). */
    fun saveUserDict(): Boolean = libraryLoaded && nativeSaveUserDict()

    fun stats(): EngineStats {
        val obj = (if (libraryLoaded) parse(nativeStats()) else null) ?: JSONObject()
        return EngineStats(
            ready = obj.optBoolean("ready", false),
            rerankerLoaded = obj.optBoolean("reranker_loaded", false),
            useReranker = obj.optBoolean("use_reranker", true),
            learningEnabled = obj.optBoolean("learning_enabled", true),
            recordingPaused = obj.optBoolean("recording_paused", false),
            csAiBoost = obj.optBoolean("cs_ai_boost", false),
            totalSteps = obj.optLong("total_steps", 0L),
            activeVocabWords = obj.optInt("active_vocab_words", 0),
            activeOovWords = obj.optInt("active_oov_words", 0),
            activeEnglishWords = obj.optInt("active_english_words", 0),
            stagedWords = obj.optInt("staged_words", 0),
            activeBigrams = obj.optInt("active_bigrams", 0),
            lastLatencyMs = obj.optDouble("last_latency_ms", 0.0).toFloat(),
            customPhrases = obj.optInt("custom_phrases", 0),
            userDictWarning = obj.optString("user_dict_warning", "").ifEmpty { null }
        )
    }

    /** (Re)loads the custom phrases file; the number of phrases, or null when it failed. */
    fun loadCustomPhrases(path: String): Int? {
        val obj = (if (libraryLoaded) parse(nativeLoadCustomPhrases(path)) else null) ?: return null
        return if (obj.optBoolean("ok", false)) obj.optInt("count", 0) else null
    }

    fun listUserWords(query: String, offset: Int, limit: Int): UserWordPage {
        val obj = (if (libraryLoaded) parse(nativeListUserWords(query, offset, limit)) else null)
            ?: return UserWordPage(0, emptyList())
        val arr = obj.optJSONArray("items") ?: JSONArray()
        val items = (0 until arr.length()).mapNotNull { i ->
            val w = arr.optJSONObject(i) ?: return@mapNotNull null
            val text = w.optString("text", "")
            if (text.isEmpty()) {
                null
            } else {
                UserWord(
                    text = text,
                    pinyin = w.optString("pinyin", ""),
                    kind = w.optString("kind", ""),
                    count = w.optDouble("count", 0.0).toFloat(),
                    active = w.optBoolean("active", false)
                )
            }
        }
        return UserWordPage(obj.optInt("total", items.size), items)
    }

    /** Forgets every learned entry with this text; returns how many were removed. */
    fun forgetUserWord(text: String): Int = if (libraryLoaded) nativeForgetUserWord(text) else 0

    fun clearUserDict(): DictResult = dictResult(if (libraryLoaded) nativeClearUserDict() else null)

    fun exportUserDict(path: String): DictResult =
        dictResult(if (libraryLoaded) nativeExportUserDict(path) else null)

    fun importUserDict(path: String): DictResult =
        dictResult(if (libraryLoaded) nativeImportUserDict(path) else null)

    /** Fuzzy-pinyin rules offered in settings, as (id, label). */
    fun fuzzyRules(): List<Pair<String, String>> {
        val raw = (if (libraryLoaded) nativeFuzzyRules() else null) ?: return DEFAULT_FUZZY_RULES
        val parsed = try {
            val arr = JSONArray(raw)
            (0 until arr.length()).mapNotNull { i ->
                val pair = arr.optJSONArray(i) ?: return@mapNotNull null
                val id = pair.optString(0, "")
                if (id.isEmpty()) null else id to pair.optString(1, id)
            }
        } catch (e: JSONException) {
            emptyList()
        }
        return parsed.ifEmpty { DEFAULT_FUZZY_RULES }
    }

    private inline fun action(call: () -> String?): ActionResult {
        if (!libraryLoaded) return PASS_THROUGH
        return parseAction(call())
    }

    private fun parse(raw: String?): JSONObject? {
        if (raw.isNullOrEmpty()) return null
        return try {
            JSONObject(raw)
        } catch (e: JSONException) {
            Log.w(TAG, "bad engine reply: $raw", e)
            null
        }
    }

    private fun dictResult(raw: String?): DictResult {
        val obj = parse(raw) ?: return DictResult(false, "引擎没有返回结果", null, null, 0, 0, 0)
        return DictResult(
            ok = obj.optBoolean("ok", false),
            error = obj.optString("error", "").ifEmpty { null },
            errorKind = obj.optString("error_kind", "").ifEmpty { null },
            backup = obj.optString("backup", "").ifEmpty { null },
            added = obj.optInt("added", 0),
            merged = obj.optInt("merged", 0),
            skipped = obj.optInt("skipped", 0)
        )
    }

    private fun parseAction(raw: String?): ActionResult {
        val obj = parse(raw) ?: return PASS_THROUGH.copy(error = "invalid engine reply")
        val arr = obj.optJSONArray("candidates")
        val cands = if (arr != null) List(arr.length()) { i -> arr.optString(i, "") } else emptyList()
        val preds = obj.optJSONArray("predictions")
        val predictions = if (preds != null) {
            List(preds.length()) { i -> preds.optString(i, "") }.filter { it.isNotBlank() }
        } else {
            emptyList()
        }
        return ActionResult(
            action = obj.optString("action", "pass_through"),
            commitText = if (obj.has("commit_text") && !obj.isNull("commit_text")) {
                obj.optString("commit_text")
            } else {
                null
            },
            undoPrevious = obj.optBoolean("undo_previous", false),
            composing = obj.optBoolean("composing", false),
            isChinese = obj.optString("mode", "zh") == "zh",
            inlinePreedit = obj.optString("inline_preedit", ""),
            panelPreedit = obj.optString("panel_preedit", ""),
            candidates = cands,
            singleCharMode = obj.optBoolean("single_char_mode", false),
            latencyMs = obj.optDouble("latency_ms", 0.0).toFloat(),
            predictions = predictions,
            error = obj.optString("error", "").ifEmpty { null }
        )
    }
}
