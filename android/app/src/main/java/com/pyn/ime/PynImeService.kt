package com.pyn.ime

import android.content.ClipboardManager
import android.content.Intent
import android.content.SharedPreferences
import android.content.res.Configuration
import android.inputmethodservice.InputMethodService
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.util.Log
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.FrameLayout
import android.widget.LinearLayout
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.abs

/**
 * Threading: the UI thread only handles touches and draws. Every engine call and every
 * InputConnection edit runs on [worker] in order; results come back to the UI thread through
 * [mainHandler] to refresh the candidate bar and keyboard. Nothing on the UI thread calls into the
 * native engine while typing, so a slow decode can no longer drop frames.
 *
 * Fields marked "engine thread" are written only on the worker ([lastComposingLen] is also read by
 * [onUpdateSelection] as a hint, hence volatile).
 */
class PynImeService : InputMethodService() {

    companion object {
        private const val TAG = "PynImeService"
        /** Characters `ime-ipc::session` maps to Chinese punctuation (see `is_mapped_punct`). */
        private const val ENGINE_MAPPED_PUNCT = ",.?!;:()<>\\\"'^_"
        private const val CAPS_FLAGS = InputType.TYPE_TEXT_FLAG_CAP_CHARACTERS or
            InputType.TYPE_TEXT_FLAG_CAP_WORDS or InputType.TYPE_TEXT_FLAG_CAP_SENTENCES
        /** Selection updates this soon after our own edit are echoes of it, not cursor moves. */
        private const val OWN_EDIT_ECHO_MS = 300L
    }

    /** What the area below the candidate bar shows. */
    private enum class Panel { LETTERS, SYMBOLS, NUMBERS, EMOJI, CLIPBOARD }

    private lateinit var prefs: Prefs
    private lateinit var feedback: KeyFeedback
    private val worker = EngineWorker()
    private val mainHandler = Handler(Looper.getMainLooper())

    private var candidateBar: CandidateBarView? = null
    private var qwertyView: QwertyKeyboardView? = null
    private var symbolView: SymbolKeyboardView? = null
    private var numberView: NumberKeyboardView? = null
    private var emojiPanel: EmojiPanelView? = null
    private var clipboardPanel: ClipboardPanelView? = null
    private var previewOverlay: KeyPreviewOverlay? = null

    // UI thread state.
    private var appliedAccent: Int? = null
    private val prefsListener = SharedPreferences.OnSharedPreferenceChangeListener { _, key ->
        mainHandler.post { onPrefChanged(key) }
    }
    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener { captureClipboard() }
    private var clipListenerRegistered = false
    private var isChineseMode: Boolean = true
    private var panel = Panel.LETTERS
    private var candidatesExpanded = false
    /** The focused field takes numbers (number / phone / date / time): the keypad is its default. */
    private var numericField = false
    /** The field asks for English (password, e-mail, URL): mode toggles there are not remembered. */
    private var forcedEnglishField = false

    // Engine thread state.
    @Volatile
    private var lastComposingLen: Int = 0
    @Volatile
    private var lastComposingEditMs: Long = 0L
    @Volatile
    private var currentImeAction: Int = EditorInfo.IME_ACTION_NONE
    /** Preedit last written into the editor, to check it survived a restarted input. */
    private var lastInlinePreedit: String = ""
    /** Input type of the focused field (auto-capitalisation). */
    @Volatile
    private var currentInputType: Int = 0
    /** Digits typed on the keypad go out as key events: some code-entry fields only read those. */
    @Volatile
    private var digitsAsKeyEvents = false
    @Volatile
    private var hasSelection = false
    /** When we last edited the editor ourselves (commits, preedit, deletes). */
    @Volatile
    private var lastOwnEditMs: Long = 0L

    // Backspace auto-repeat: release cancels queued repeats, and at most one repeat is queued.
    private val backspaceGeneration = AtomicInteger(0)
    private val backspaceRepeatQueued = AtomicBoolean(false)

    /** Engine readiness without touching JNI (which would wait for an in-flight decode). */
    private fun engineReady(): Boolean = ModelManager.state is ModelManager.State.Ready

    private val modelListener: (ModelManager.State) -> Unit = { st ->
        when (st) {
            is ModelManager.State.Idle -> candidateBar?.setStatus("")
            is ModelManager.State.Loading -> candidateBar?.setStatus(st.stage)
            is ModelManager.State.Ready -> {
                worker.post { prefs.syncToEngine() }
                candidateBar?.setStatus(idleStatus())
            }
            is ModelManager.State.Error -> candidateBar?.setStatus("加载失败：${st.message}")
        }
    }

    override fun onCreate() {
        super.onCreate()
        prefs = Prefs(this)
        feedback = KeyFeedback(this).apply { load(prefs) }
        prefs.registerListener(prefsListener)
        ModelManager.addListener(modelListener)
        ModelManager.ensureInitialized(this)
    }

    override fun onDestroy() {
        prefs.unregisterListener(prefsListener)
        ModelManager.removeListener(modelListener)
        unregisterClipboardListener()
        // After everything already queued (the last commit), then stop the engine thread.
        worker.post { ModelManager.saveUserDictAsync() }
        worker.quitSafely()
        super.onDestroy()
    }

    override fun onCreateInputView(): View {
        val bar = CandidateBarView(this)
        val overlay = KeyPreviewOverlay(this)
        val qwerty = QwertyKeyboardView(this)
        val symbols = SymbolKeyboardView(this)
        val numbers = NumberKeyboardView(this)
        val emoji = EmojiPanelView(this)
        val clipboard = ClipboardPanelView(this)
        for (v in listOf(symbols, numbers, emoji, clipboard)) v.visibility = View.GONE
        qwerty.previewOverlay = overlay
        symbols.previewOverlay = overlay
        qwerty.feedback = feedback
        symbols.feedback = feedback
        numbers.feedback = feedback
        emoji.feedback = feedback
        clipboard.feedback = feedback

        val container = FrameLayout(this).apply {
            clipChildren = false
            clipToPadding = false
            for (v in listOf(qwerty, symbols, numbers, emoji, clipboard)) {
                addView(v, FrameLayout.LayoutParams(
                    FrameLayout.LayoutParams.MATCH_PARENT,
                    FrameLayout.LayoutParams.WRAP_CONTENT
                ))
            }
            addView(bar.expandedPanel, FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                KeyboardMetrics.bodyHeightPx(this@PynImeService)
            ))
        }

        val column = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            clipChildren = false
            clipToPadding = false
            addView(bar, LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            ))
            addView(container, LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                LinearLayout.LayoutParams.WRAP_CONTENT
            ))
        }
        // Key previews are drawn by an overlay above everything, so a top-row preview can extend
        // over the candidate bar instead of hiding under the finger.
        val root = FrameLayout(this).apply {
            clipChildren = false
            clipToPadding = false
            addView(column, FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.WRAP_CONTENT
            ))
            addView(overlay, FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT
            ))
        }

        bar.listener = object : CandidateBarView.Listener {
            override fun onPickCandidate(index: Int) {
                if (!engineReady()) return
                val ic = currentInputConnection
                worker.post {
                    applyAction(ic, NativeEngine.pickCandidate(index, readContextBefore(ic)))
                }
            }

            override fun onPickPrediction(text: String) {
                val ic = currentInputConnection
                worker.post { commitPrediction(ic, text) }
            }

            override fun onToggleExpand(expanded: Boolean) {
                candidatesExpanded = expanded
                applyPanelVisibility()
            }

            override fun onToggleSingleChar() {
                if (!engineReady()) return
                val ic = currentInputConnection
                worker.post {
                    applyAction(
                        ic,
                        NativeEngine.handleKey(NativeEngine.KEY_TOGGLE_SINGLE_CHAR, readContextBefore(ic))
                    )
                }
            }

            override fun onOpenSettings() {
                val intent = Intent(this@PynImeService, SettingsActivity::class.java).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                startActivity(intent)
            }

            override fun onOpenEmoji() = showPanel(Panel.EMOJI)

            override fun onOpenClipboard() = showPanel(Panel.CLIPBOARD)
        }

        qwerty.listener = object : QwertyKeyboardView.Listener {
            override fun onLetter(ch: Char, isUpper: Boolean) {
                bar.clearPredictions()
                val ic = currentInputConnection
                val out = (if (isUpper) ch.uppercaseChar() else ch).toString()
                if (!engineReady()) {
                    ic?.commitText(out, 1)
                    return
                }
                val handle = { decode: Boolean ->
                    // A deferred letter only extends the keys, so it needs no context round trip.
                    val ctx = if (decode) readContextBefore(ic) else ""
                    val res = NativeEngine.handleChar(ch, isUpper, ctx, decode)
                    if (res.action == "pass_through" && res.error == null) {
                        // English mode / Shift+letter: the engine defers to the host; type it ourselves.
                        commitPassThrough(ic, out, res)
                    } else {
                        applyAction(ic, res, showCandidates = decode)
                    }
                }
                if (isUpper) worker.post { handle(true) } else worker.postLetter(handle)
            }

            override fun onSeparator() {
                val ic = currentInputConnection
                if (!engineReady()) {
                    ic?.commitText("'", 1)
                    return
                }
                worker.post {
                    val res = NativeEngine.handleKey(NativeEngine.KEY_APOSTROPHE, readContextBefore(ic))
                    if (res.action == "pass_through") commitPassThrough(ic, "'", res) else applyAction(ic, res)
                }
            }

            override fun onBackspace(repeat: Boolean, byWord: Boolean) {
                bar.clearPredictions()
                handleBackspace(repeat, byWord)
            }

            override fun onBackspaceRelease() {
                backspaceGeneration.incrementAndGet()
            }

            override fun onSpace() {
                bar.clearPredictions()
                val ic = currentInputConnection
                if (!engineReady()) {
                    ic?.commitText(" ", 1)
                    return
                }
                worker.post {
                    val res = NativeEngine.handleKey(NativeEngine.KEY_SPACE, readContextBefore(ic))
                    if (res.action == "pass_through") commitOwnText(ic, " ")
                    applyAction(ic, res)
                }
            }

            override fun onEnter() {
                bar.clearPredictions()
                enterKey()
            }

            override fun onPunct(ch: Char) {
                bar.clearPredictions()
                val ic = currentInputConnection
                if (!engineReady()) {
                    ic?.commitText(ch.toString(), 1)
                    return
                }
                worker.post {
                    val res = NativeEngine.handleChar(ch, false, readContextBefore(ic))
                    if (res.action == "pass_through") commitPassThrough(ic, ch.toString(), res) else applyAction(ic, res)
                }
            }

            override fun onToggleMode() {
                isChineseMode = !isChineseMode
                // Remembered for ordinary text fields; e-mail / password / URL fields stay English.
                if (!forcedEnglishField && !numericField) prefs.lastChineseMode = isChineseMode
                syncModeToViews()
                updateAutoCaps()
                if (!engineReady()) return
                val ic = currentInputConnection
                val chinese = isChineseMode
                worker.post { applyAction(ic, NativeEngine.setMode(chinese, readContextBefore(ic))) }
            }

            override fun onQuickSymbol(ch: Char) {
                bar.clearPredictions()
                // Punctuation the engine maps (，。？！（）“” …) keeps the normal punctuation path,
                // including committing the top candidate first while composing.
                if (ch in ENGINE_MAPPED_PUNCT) {
                    onPunct(ch)
                    return
                }
                if (ch in '0'..'9') {
                    commitDigit(ch)
                    return
                }
                // Other symbols are literal; while composing, commit the top candidate first.
                commitLiteral(currentInputConnection, ch.toString())
            }

            override fun onOpenSymbols() {
                // In number fields "?123" goes back to the keypad.
                showPanel(if (numericField) Panel.NUMBERS else Panel.SYMBOLS)
            }

            override fun onCursorMove(steps: Int) = moveCursor(steps)

            override fun onSwitchIme() = switchToNextIme()

            override fun onPickIme() = showImePicker()
        }

        symbols.listener = object : SymbolKeyboardView.Listener {
            override fun onSymbol(text: String) {
                bar.clearPredictions()
                if (text.length == 1 && text[0] in '0'..'9') {
                    commitDigit(text[0])
                } else {
                    commitLiteral(currentInputConnection, text)
                }
            }

            override fun onBackspace(repeat: Boolean, byWord: Boolean) {
                bar.clearPredictions()
                handleBackspace(repeat, byWord)
            }

            override fun onBackspaceRelease() {
                backspaceGeneration.incrementAndGet()
            }

            override fun onSpace() {
                bar.clearPredictions()
                panelSpace()
            }

            override fun onEnter() {
                bar.clearPredictions()
                enterKey()
            }

            override fun onBackToLetters() = showPanel(Panel.LETTERS)

            override fun onOpenEmoji() = showPanel(Panel.EMOJI)
        }

        numbers.listener = object : NumberKeyboardView.Listener {
            override fun onText(text: String) {
                bar.clearPredictions()
                val ic = currentInputConnection
                val ch = text.singleOrNull()
                if (ch != null && ch in '0'..'9' && digitsAsKeyEvents) {
                    worker.post { typeDigitKey(ic, ch) }
                } else {
                    commitLiteral(ic, text)
                }
            }

            override fun onBackspace(repeat: Boolean, byWord: Boolean) {
                bar.clearPredictions()
                handleBackspace(repeat, byWord)
            }

            override fun onBackspaceRelease() {
                backspaceGeneration.incrementAndGet()
            }

            override fun onEnter() {
                bar.clearPredictions()
                enterKey()
            }

            override fun onSwitchToLetters() = showPanel(Panel.LETTERS)
        }

        emoji.listener = object : EmojiPanelView.Listener {
            override fun onEmoji(text: String) {
                bar.clearPredictions()
                commitLiteral(currentInputConnection, text)
            }

            override fun onSpace() {
                bar.clearPredictions()
                panelSpace()
            }

            override fun onBackspace(repeat: Boolean, byWord: Boolean) {
                bar.clearPredictions()
                handleBackspace(repeat, byWord)
            }

            override fun onBackspaceRelease() {
                backspaceGeneration.incrementAndGet()
            }

            override fun onClose() = showPanel(defaultPanel())
        }

        clipboard.listener = object : ClipboardPanelView.Listener {
            override fun onPaste(text: String) {
                bar.clearPredictions()
                commitLiteral(currentInputConnection, text)
                showPanel(defaultPanel())
            }

            override fun onClose() = showPanel(defaultPanel())
        }

        candidateBar = bar
        qwertyView = qwerty
        symbolView = symbols
        numberView = numbers
        emojiPanel = emoji
        clipboardPanel = clipboard
        previewOverlay = overlay
        appliedAccent = null

        applyPrefsToViews()
        numbers.configure(currentInputEditorInfo)
        candidatesExpanded = false
        applyPanelVisibility()
        syncModeToViews()
        modelListener(ModelManager.state)
        return root
    }

    override fun onStartInputView(info: EditorInfo?, restarting: Boolean) {
        super.onStartInputView(info, restarting)
        ModelManager.ensureInitialized(this)
        applyPrefsToViews()

        val ic = currentInputConnection
        val wasNumeric = numericField
        val wasPrivate = Prefs.privateFieldActive
        numericField = isNumericField(info)
        forcedEnglishField = shouldDefaultEnglish(info)
        currentInputType = info?.inputType ?: 0
        digitsAsKeyEvents = numericField
        hasSelection = info != null && info.initialSelStart != info.initialSelEnd
        // Password fields and apps asking for no personalized learning (e.g. incognito tabs):
        // learned words still work, but nothing is recorded and no text is read around the caret.
        Prefs.privateFieldActive = isPrivateField(info)
        numberView?.configure(info)
        updateEnterActionLabel(info)
        qwertyView?.showGlobeKey = shouldShowGlobeKey()
        registerClipboardListener()

        if (restarting && wasNumeric == numericField) {
            // The same field restarted (the app replaced its text, or the keyboard was recreated,
            // e.g. after rotation): keep the composition, mode and panel, and redraw them.
            applyPanelVisibility()
            syncModeToViews()
            if (engineReady()) candidateBar?.setStatus(idleStatus())
            val privacyChanged = wasPrivate != Prefs.privateFieldActive
            worker.post {
                if (privacyChanged) prefs.syncToEngine()
                restoreAfterRestart(ic, info)
            }
            return
        }

        panel = defaultPanel()
        candidateBar?.collapseIfExpanded()
        candidatesExpanded = false
        previewOverlay?.clear()
        applyPanelVisibility()
        qwertyView?.resetShiftIfOnce()
        qwertyView?.isComposing = false

        isChineseMode = !forcedEnglishField && !numericField && prefs.lastChineseMode
        if (engineReady()) candidateBar?.setStatus(idleStatus())
        syncModeToViews()
        candidateBar?.setCandidates(false, "", emptyList(), false)

        val chinese = isChineseMode
        worker.post {
            lastComposingLen = 0
            lastInlinePreedit = ""
            if (NativeEngine.isReady()) {
                prefs.syncToEngine()
                NativeEngine.resetSession()
                NativeEngine.setMode(chinese, "")
            }
            updateAutoCapsOnEngineThread(ic)
        }
    }

    override fun onFinishInputView(finishingInput: Boolean) {
        super.onFinishInputView(finishingInput)
        Prefs.privateFieldActive = false
        val ic = currentInputConnection
        qwertyView?.isComposing = false
        previewOverlay?.clear()
        candidateBar?.setCandidates(false, "", emptyList(), false)
        unregisterClipboardListener()
        worker.post {
            if (NativeEngine.isReady()) {
                if (lastComposingLen > 0) ic?.finishComposingText()
                NativeEngine.resetSession()
                ModelManager.saveUserDictAsync()
            }
            lastComposingLen = 0
            lastInlinePreedit = ""
        }
    }

    override fun onEvaluateFullscreenMode(): Boolean = false

    override fun onUpdateSelection(
        oldSelStart: Int,
        oldSelEnd: Int,
        newSelStart: Int,
        newSelEnd: Int,
        candidatesStart: Int,
        candidatesEnd: Int
    ) {
        super.onUpdateSelection(
            oldSelStart, oldSelEnd, newSelStart, newSelEnd, candidatesStart, candidatesEnd
        )
        hasSelection = newSelStart != newSelEnd
        val composingLen = lastComposingLen
        if (composingLen <= 0) {
            // The user moved the caret: next-word suggestions no longer fit there.
            if (candidateBar?.showingPredictions == true &&
                SystemClock.uptimeMillis() - lastOwnEditMs > OWN_EDIT_ECHO_MS
            ) {
                candidateBar?.clearPredictions()
            }
            updateAutoCaps()
            return
        }
        // Ignore transient callbacks fired immediately after our own setComposingText.
        if (SystemClock.uptimeMillis() - lastComposingEditMs < 200L) return

        val cursorLeftSpan = candidatesStart >= 0 && candidatesEnd >= 0 &&
            (candidatesEnd - candidatesStart) == composingLen &&
            (newSelStart < candidatesStart || newSelStart > candidatesEnd)
        val spanClearedExternally = candidatesStart == -1 && candidatesEnd == -1 &&
            (oldSelStart != newSelStart || oldSelEnd != newSelEnd)

        if (cursorLeftSpan || spanClearedExternally) {
            Log.i(
                TAG,
                "reset on selection jump sel=$newSelStart..$newSelEnd cand=$candidatesStart..$candidatesEnd len=$composingLen"
            )
            val ic = currentInputConnection
            worker.post {
                // Skip if typing moved on since this callback was generated.
                if (lastComposingLen != composingLen) return@post
                ic?.finishComposingText()
                if (NativeEngine.isReady()) NativeEngine.resetSession()
                lastComposingLen = 0
                lastInlinePreedit = ""
                mainHandler.post {
                    qwertyView?.isComposing = false
                    candidateBar?.setCandidates(false, "", emptyList(), false)
                }
            }
        }
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        refreshThemeViews()
    }

    private fun refreshThemeViews() {
        candidateBar?.refreshTheme()
        qwertyView?.refreshTheme()
        symbolView?.refreshTheme()
        numberView?.refreshTheme()
        emojiPanel?.refreshTheme()
        clipboardPanel?.refreshTheme()
        previewOverlay?.palette = KeyboardTheme.current(this)
    }

    /** Re-themes the views when the accent changed (settings page, possibly while visible). */
    private fun applyAccentIfChanged() {
        val accent = prefs.accentColor
        if (appliedAccent != accent) {
            appliedAccent = accent
            refreshThemeViews()
        }
    }

    private fun onPrefChanged(key: String?) {
        when (key) {
            Prefs.KEY_ACCENT_COLOR -> applyAccentIfChanged()
            // The clipboard is only watched while the keyboard is shown.
            "clipboard_history" -> if (prefs.clipboardHistoryEnabled && isInputViewShown) {
                registerClipboardListener()
            } else {
                unregisterClipboardListener()
            }
            else -> applyPrefsToViews()
        }
    }

    private fun applyPrefsToViews() {
        applyAccentIfChanged()
        feedback.load(prefs)
        val delay = prefs.longPressDelayMs.toLong()
        val preview = prefs.keyPreviewEnabled
        qwertyView?.keyPreviewEnabled = preview
        qwertyView?.longPressDelayMs = delay
        symbolView?.keyPreviewEnabled = preview
        symbolView?.longPressDelayMs = delay
        numberView?.longPressDelayMs = delay
        emojiPanel?.longPressDelayMs = delay
        KeyRepeater.wordMode = prefs.backspaceByWord
        relayoutBody()
    }

    /** Applies the keyboard height setting (and the landscape reduction) to every panel. */
    private fun relayoutBody() {
        val h = KeyboardMetrics.bodyHeightPx(this)
        candidateBar?.expandedPanel?.let { p ->
            val lp = p.layoutParams
            if (lp != null && lp.height != h) {
                lp.height = h
                p.layoutParams = lp
            }
        }
        qwertyView?.requestLayout()
        symbolView?.requestLayout()
        numberView?.requestLayout()
        emojiPanel?.requestLayout()
        clipboardPanel?.requestLayout()
    }

    private fun syncModeToViews() {
        qwertyView?.isChineseMode = isChineseMode
        symbolView?.isChineseMode = isChineseMode
    }

    private fun defaultPanel(): Panel = if (numericField) Panel.NUMBERS else Panel.LETTERS

    private fun showPanel(target: Panel) {
        panel = target
        previewOverlay?.clear()
        if (candidatesExpanded) candidateBar?.collapseIfExpanded()
        when (target) {
            Panel.SYMBOLS -> {
                symbolView?.isChineseMode = isChineseMode
                symbolView?.resetPage()
            }
            Panel.EMOJI -> emojiPanel?.open()
            Panel.CLIPBOARD -> captureClipboard()
            else -> Unit
        }
        applyPanelVisibility()
        if (target == Panel.LETTERS) updateAutoCaps()
    }

    private fun applyPanelVisibility() {
        fun vis(show: Boolean) = if (show) View.VISIBLE else View.GONE
        val expanded = candidatesExpanded
        qwertyView?.visibility = vis(!expanded && panel == Panel.LETTERS)
        symbolView?.visibility = vis(!expanded && panel == Panel.SYMBOLS)
        numberView?.visibility = vis(!expanded && panel == Panel.NUMBERS)
        emojiPanel?.visibility = vis(!expanded && panel == Panel.EMOJI)
        clipboardPanel?.visibility = vis(!expanded && panel == Panel.CLIPBOARD)
        candidateBar?.expandedPanel?.visibility = vis(expanded)
    }

    private fun isNumericField(info: EditorInfo?): Boolean {
        val cls = (info?.inputType ?: 0) and InputType.TYPE_MASK_CLASS
        return cls == InputType.TYPE_CLASS_NUMBER || cls == InputType.TYPE_CLASS_PHONE ||
            cls == InputType.TYPE_CLASS_DATETIME
    }

    /** Fields whose input must never be learned or read as context. */
    private fun isPrivateField(info: EditorInfo?): Boolean {
        if (info == null) return false
        if ((info.imeOptions and EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING) != 0) return true
        val cls = info.inputType and InputType.TYPE_MASK_CLASS
        val variation = info.inputType and InputType.TYPE_MASK_VARIATION
        return when (cls) {
            InputType.TYPE_CLASS_TEXT -> variation == InputType.TYPE_TEXT_VARIATION_PASSWORD ||
                variation == InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD ||
                variation == InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD
            InputType.TYPE_CLASS_NUMBER -> variation == InputType.TYPE_NUMBER_VARIATION_PASSWORD
            else -> false
        }
    }

    private fun idleStatus(): String = if (Prefs.privateFieldActive) "无痕 · 不学习" else ""

    /** Password, e-mail and URL fields (and number-like fields) start in English. */
    private fun shouldDefaultEnglish(info: EditorInfo?): Boolean {
        if (info == null) return false
        val variation = info.inputType and InputType.TYPE_MASK_VARIATION
        return when (info.inputType and InputType.TYPE_MASK_CLASS) {
            InputType.TYPE_CLASS_NUMBER, InputType.TYPE_CLASS_PHONE, InputType.TYPE_CLASS_DATETIME -> true
            InputType.TYPE_CLASS_TEXT -> when (variation) {
                InputType.TYPE_TEXT_VARIATION_PASSWORD,
                InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD,
                InputType.TYPE_TEXT_VARIATION_WEB_PASSWORD,
                InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS,
                InputType.TYPE_TEXT_VARIATION_WEB_EMAIL_ADDRESS,
                InputType.TYPE_TEXT_VARIATION_URI -> true
                else -> false
            }
            else -> false
        }
    }

    private fun updateEnterActionLabel(info: EditorInfo?) {
        val imeOptions = info?.imeOptions ?: 0
        val noAction = (imeOptions and EditorInfo.IME_FLAG_NO_ENTER_ACTION) != 0
        val action = if (noAction) EditorInfo.IME_ACTION_NONE else (imeOptions and EditorInfo.IME_MASK_ACTION)
        currentImeAction = action
        val label = when (action) {
            EditorInfo.IME_ACTION_SEARCH -> "搜索"
            EditorInfo.IME_ACTION_SEND -> "发送"
            EditorInfo.IME_ACTION_GO -> "前往"
            EditorInfo.IME_ACTION_NEXT -> "下一项"
            EditorInfo.IME_ACTION_DONE -> "完成"
            EditorInfo.IME_ACTION_PREVIOUS -> "上一项"
            else -> "换行"
        }
        qwertyView?.enterLabel = label
        symbolView?.enterLabel = label
        numberView?.enterLabel = if (label == "换行") "确定" else label
    }

    // ---------------------------------------------------------------- system keyboard switching

    private fun imm(): InputMethodManager = getSystemService(INPUT_METHOD_SERVICE) as InputMethodManager

    /** The globe key is shown only when the system asks for it. */
    private fun shouldShowGlobeKey(): Boolean = try {
        if (Build.VERSION.SDK_INT >= 28) shouldOfferSwitchingToNextInputMethod() else legacyShouldOfferSwitching()
    } catch (e: RuntimeException) {
        false
    }

    @Suppress("DEPRECATION")
    private fun legacyShouldOfferSwitching(): Boolean {
        val token = window?.window?.attributes?.token ?: return false
        return imm().shouldOfferSwitchingToNextInputMethod(token)
    }

    private fun switchToNextIme() {
        val switched = try {
            if (Build.VERSION.SDK_INT >= 28) switchToNextInputMethod(false) else legacySwitchToNext()
        } catch (e: RuntimeException) {
            false
        }
        if (!switched) showImePicker()
    }

    @Suppress("DEPRECATION")
    private fun legacySwitchToNext(): Boolean {
        val token = window?.window?.attributes?.token ?: return false
        return imm().switchToNextInputMethod(token, false)
    }

    private fun showImePicker() {
        imm().showInputMethodPicker()
    }

    // ---------------------------------------------------------------- clipboard (only while shown)

    private fun registerClipboardListener() {
        if (clipListenerRegistered || !prefs.clipboardHistoryEnabled) return
        val cm = getSystemService(ClipboardManager::class.java) ?: return
        cm.addPrimaryClipChangedListener(clipListener)
        clipListenerRegistered = true
        captureClipboard()
    }

    private fun unregisterClipboardListener() {
        if (!clipListenerRegistered) return
        getSystemService(ClipboardManager::class.java)?.removePrimaryClipChangedListener(clipListener)
        clipListenerRegistered = false
    }

    private fun captureClipboard() {
        if (!prefs.clipboardHistoryEnabled) return
        val cm = getSystemService(ClipboardManager::class.java) ?: return
        try {
            // In private fields the clip is only marked as seen, so it is never stored later.
            ClipboardHistory.capture(this, cm, store = !Prefs.privateFieldActive)
        } catch (e: RuntimeException) {
            Log.w(TAG, "clipboard read failed", e)
        }
    }

    // ---------------------------------------------------------------- UI-thread key helpers

    /** One Backspace, or one repeat while it is held. */
    private fun handleBackspace(repeat: Boolean, byWord: Boolean) {
        // A repeat while the previous one is still queued is skipped, so releasing the key stops
        // deleting at once instead of draining a backlog.
        if (repeat && !backspaceRepeatQueued.compareAndSet(false, true)) return
        val generation = backspaceGeneration.get()
        val ic = currentInputConnection
        worker.post {
            if (repeat) {
                backspaceRepeatQueued.set(false)
                if (generation != backspaceGeneration.get()) return@post
            }
            backspaceOnEngineThread(ic, byWord)
        }
    }

    private fun enterKey() {
        val ic = currentInputConnection
        if (!engineReady()) {
            worker.post { performEnterAction(ic) }
            return
        }
        worker.post {
            if (lastComposingLen > 0) {
                val res = NativeEngine.handleKey(NativeEngine.KEY_ENTER, readContextBefore(ic))
                if (res.action != "pass_through") {
                    applyAction(ic, res)
                    return@post
                }
            }
            performEnterAction(ic)
        }
    }

    /** Space from the symbol / emoji panels: confirms a composition, otherwise types a space. */
    private fun panelSpace() {
        val ic = currentInputConnection
        if (!engineReady()) {
            ic?.commitText(" ", 1)
            return
        }
        worker.post {
            if (lastComposingLen > 0) {
                val res = NativeEngine.handleKey(NativeEngine.KEY_SPACE, readContextBefore(ic))
                if (res.action == "pass_through") commitOwnText(ic, " ")
                applyAction(ic, res)
            } else {
                commitOwnText(ic, " ")
            }
        }
    }

    /** A digit from the letter / symbol keyboards: while composing, `v` + digits keeps composing. */
    private fun commitDigit(ch: Char) {
        val ic = currentInputConnection
        if (!engineReady()) {
            ic?.commitText(ch.toString(), 1)
            return
        }
        worker.post {
            if (lastComposingLen > 0) {
                applyAction(ic, NativeEngine.handleDigit(ch, readContextBefore(ic)))
            } else {
                commitOwnText(ic, ch.toString())
            }
        }
    }

    /** Space bar slide: arrow keys, stopping at the ends of the text (an arrow key there would move focus). */
    private fun moveCursor(steps: Int) {
        if (steps == 0) return
        val ic = currentInputConnection ?: return
        worker.post {
            if (lastComposingLen > 0) return@post
            val left = steps < 0
            val code = if (left) KeyEvent.KEYCODE_DPAD_LEFT else KeyEvent.KEYCODE_DPAD_RIGHT
            repeat(abs(steps).coerceAtMost(30)) {
                val edge = if (left) ic.getTextBeforeCursor(1, 0) else ic.getTextAfterCursor(1, 0)
                if (edge.isNullOrEmpty()) return@post
                sendDownUp(ic, code)
            }
        }
    }

    private fun updateAutoCaps() {
        if (isChineseMode || panel != Panel.LETTERS) return
        val ic = currentInputConnection
        worker.post { updateAutoCapsOnEngineThread(ic) }
    }

    // ---------------------------------------------------------------- engine thread helpers

    /** Engine thread: English auto-capitalisation as the field asks (`getCursorCapsMode`). */
    private fun updateAutoCapsOnEngineThread(ic: InputConnection?) {
        val type = currentInputType
        val wanted = prefs.autoCapitalize && (type and CAPS_FLAGS) != 0 && lastComposingLen == 0
        val caps = wanted && (ic?.getCursorCapsMode(type) ?: 0) != 0
        mainHandler.post {
            if (!isChineseMode) qwertyView?.setAutoCaps(caps)
        }
    }

    /** Engine thread: after a restarted input, keep the composition only if the editor still has it. */
    private fun restoreAfterRestart(ic: InputConnection?, info: EditorInfo?) {
        val len = lastComposingLen
        if (len > 0 && NativeEngine.isReady()) {
            val before = ic?.getTextBeforeCursor(len, 0)?.toString()
            val selStart = info?.initialSelStart ?: -1
            val selEnd = info?.initialSelEnd ?: -1
            if (ic != null && before == lastInlinePreedit && selStart >= len && selStart == selEnd &&
                ic.setComposingRegion(selStart - len, selStart)
            ) {
                lastComposingEditMs = SystemClock.uptimeMillis()
                applyAction(ic, NativeEngine.currentState(readContextBefore(ic)))
                return
            }
            // The editor no longer holds our composition (e.g. the app cleared the field).
            NativeEngine.resetSession()
        }
        lastComposingLen = 0
        lastInlinePreedit = ""
        mainHandler.post {
            qwertyView?.isComposing = false
            candidateBar?.setCandidates(false, "", emptyList(), false)
        }
        updateAutoCapsOnEngineThread(ic)
    }

    /** Engine thread: text before the caret, excluding our own composing span. */
    private fun readContextBefore(ic: InputConnection?): String {
        ic ?: return ""
        if (Prefs.privateFieldActive) return ""
        // Fetch slightly more text so stripping current composing span still leaves >= 24 chars of context.
        val composingLen = lastComposingLen
        val raw = ic.getTextBeforeCursor(40 + composingLen, 0)?.toString() ?: return ""
        val trimmed = if (composingLen > 0 && raw.length >= composingLen) {
            raw.dropLast(composingLen)
        } else {
            raw
        }
        return if (trimmed.length > 32) trimmed.takeLast(32) else trimmed
    }

    /**
     * Engine thread: apply [res] to the editor, then hand the visual update to the UI thread.
     * [showCandidates] is false for a deferred letter, whose candidate list is not current.
     */
    private fun applyAction(ic: InputConnection?, res: ActionResult, showCandidates: Boolean = true) {
        if (res.error != null) {
            // The engine hit an internal error and reset itself: drop our composition too.
            Log.e(TAG, "engine error: ${res.error}")
            if (lastComposingLen > 0) ic?.finishComposingText()
            lastComposingLen = 0
            lastInlinePreedit = ""
            mainHandler.post {
                qwertyView?.isComposing = false
                candidateBar?.setCandidates(false, "", emptyList(), false)
            }
            return
        }
        var ended = false
        when (res.action) {
            "update" -> {
                lastComposingLen = res.inlinePreedit.length
                lastInlinePreedit = res.inlinePreedit
                lastComposingEditMs = SystemClock.uptimeMillis()
                ic?.setComposingText(res.inlinePreedit, 1)
                if (showCandidates) {
                    Log.i(
                        TAG,
                        "update mode=${if (res.isChinese) "zh" else "en"} preeditLen=${res.inlinePreedit.length} cands=${res.candidates.size} lat=${"%.1f".format(res.latencyMs)}ms"
                    )
                }
            }
            "commit" -> {
                lastComposingLen = 0
                lastInlinePreedit = ""
                val text = res.commitText ?: ""
                if (text.isNotEmpty()) ic?.commitText(text, 1) else ic?.finishComposingText()
                ended = true
                ModelManager.noteCommit()
            }
            "cancel" -> {
                lastComposingLen = 0
                lastInlinePreedit = ""
                ic?.setComposingText("", 1)
                ic?.finishComposingText()
                ended = true
            }
            else -> {
                if (!res.composing && lastComposingLen > 0) {
                    lastComposingLen = 0
                    lastInlinePreedit = ""
                    ic?.finishComposingText()
                    ended = true
                }
            }
        }
        lastOwnEditMs = SystemClock.uptimeMillis()
        val predictions = if (res.action == "commit" && !Prefs.privateFieldActive) res.predictions else emptyList()
        mainHandler.post {
            isChineseMode = res.isChinese
            syncModeToViews()
            if (res.action == "update") {
                qwertyView?.isComposing = res.composing
                if (showCandidates) {
                    candidateBar?.setCandidates(
                        composing = res.composing,
                        panelPreedit = res.panelPreedit,
                        candidates = res.candidates,
                        singleCharMode = res.singleCharMode
                    )
                }
            } else if (ended) {
                qwertyView?.isComposing = false
                if (predictions.isNotEmpty()) {
                    candidateBar?.setPredictions(predictions)
                } else {
                    candidateBar?.setCandidates(false, "", emptyList(), false)
                }
            }
        }
    }

    /** Engine thread: commit text we produced ourselves (not through the engine). */
    private fun commitOwnText(ic: InputConnection?, text: String) {
        lastOwnEditMs = SystemClock.uptimeMillis()
        ic?.commitText(text, 1)
    }

    /** Engine thread: finish any composing span first (so it isn't replaced), then insert raw key text. */
    private fun commitPassThrough(ic: InputConnection?, text: String, res: ActionResult) {
        applyAction(ic, res)
        if (lastComposingLen > 0) {
            lastComposingLen = 0
            lastInlinePreedit = ""
            ic?.finishComposingText()
        }
        commitOwnText(ic, text)
    }

    /** Literal text (digits, symbols, emoji, pasted text): while composing, the top candidate is committed first. */
    private fun commitLiteral(ic: InputConnection?, text: String) {
        if (!engineReady()) {
            ic?.commitText(text, 1)
            return
        }
        worker.post {
            if (lastComposingLen > 0) {
                applyAction(ic, NativeEngine.commitWithSuffix(text, readContextBefore(ic)))
            } else {
                commitOwnText(ic, text)
            }
        }
    }

    /** Engine thread: a keypad digit as a key event (after confirming any composition). */
    private fun typeDigitKey(ic: InputConnection?, digit: Char) {
        if (lastComposingLen > 0 && NativeEngine.isReady()) {
            applyAction(ic, NativeEngine.commitWithSuffix("", readContextBefore(ic)))
        }
        lastOwnEditMs = SystemClock.uptimeMillis()
        sendDownUp(ic, KeyEvent.KEYCODE_0 + (digit - '0'))
    }

    /** Engine thread: a next-word suggestion was tapped; commit it and offer the next ones. */
    private fun commitPrediction(ic: InputConnection?, text: String) {
        ic ?: return
        if (lastComposingLen > 0) return // typing started meanwhile
        commitOwnText(ic, text)
        // A following Backspace deletes the suggestion; it must not undo the previous commit's learning.
        if (NativeEngine.isReady()) NativeEngine.resetSession()
        val next = if (prefs.predictNext && !Prefs.privateFieldActive && NativeEngine.isReady()) {
            NativeEngine.predictNext(readContextBefore(ic))
        } else {
            emptyList()
        }
        mainHandler.post {
            if (next.isEmpty()) candidateBar?.clearPredictions() else candidateBar?.setPredictions(next)
        }
    }

    /** Engine thread: Backspace, through the engine while composing (and to undo a just-learned commit). */
    private fun backspaceOnEngineThread(ic: InputConnection?, byWord: Boolean) {
        if (!engineReady() || !NativeEngine.isReady()) {
            deleteBefore(ic, byWord)
            return
        }
        val composing = lastComposingLen > 0
        val res = NativeEngine.handleKey(NativeEngine.KEY_BACKSPACE, if (composing) readContextBefore(ic) else "")
        if (res.action == "pass_through") deleteBefore(ic, byWord && !composing)
        applyAction(ic, res)
    }

    /**
     * Engine thread: delete the selection, or one character (a whole emoji / combined character)
     * or word before the caret. With nothing before the caret a real Delete key is sent, so code
     * boxes, recipient chips and the like can step back themselves.
     */
    private fun deleteBefore(ic: InputConnection?, byWord: Boolean) {
        ic ?: return
        lastOwnEditMs = SystemClock.uptimeMillis()
        val selected = ic.getSelectedText(0)
        if (!selected.isNullOrEmpty()) {
            ic.commitText("", 1)
            return
        }
        if (selected == null && hasSelection) {
            // The editor does not report its selection: let it delete it as a key press.
            sendDownUp(ic, KeyEvent.KEYCODE_DEL)
            return
        }
        val before = ic.getTextBeforeCursor(if (byWord) 64 else 32, 0)
        if (before.isNullOrEmpty()) {
            sendDownUp(ic, KeyEvent.KEYCODE_DEL)
            return
        }
        val n = if (byWord) TextBoundaries.lastWordLength(before) else TextBoundaries.lastGraphemeLength(before)
        ic.deleteSurroundingText(n.coerceAtLeast(1), 0)
    }

    private fun sendDownUp(ic: InputConnection?, keyCode: Int) {
        ic ?: return
        val now = SystemClock.uptimeMillis()
        val flags = KeyEvent.FLAG_SOFT_KEYBOARD or KeyEvent.FLAG_KEEP_TOUCH_MODE
        ic.sendKeyEvent(
            KeyEvent(now, now, KeyEvent.ACTION_DOWN, keyCode, 0, 0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, flags)
        )
        ic.sendKeyEvent(
            KeyEvent(now, now, KeyEvent.ACTION_UP, keyCode, 0, 0, KeyCharacterMap.VIRTUAL_KEYBOARD, 0, flags)
        )
    }

    private fun performEnterAction(ic: InputConnection?) {
        ic ?: return
        lastOwnEditMs = SystemClock.uptimeMillis()
        val action = currentImeAction
        if (action != EditorInfo.IME_ACTION_NONE && action != EditorInfo.IME_ACTION_UNSPECIFIED) {
            if (ic.performEditorAction(action)) return
        }
        sendDownUp(ic, KeyEvent.KEYCODE_ENTER)
    }
}
