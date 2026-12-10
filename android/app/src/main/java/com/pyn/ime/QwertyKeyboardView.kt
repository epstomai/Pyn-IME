package com.pyn.ime

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.os.Handler
import android.os.Looper
import android.view.MotionEvent
import android.view.View
import kotlin.math.abs

class QwertyKeyboardView(context: Context) : View(context), VirtualKeyHost {

    enum class ShiftState { OFF, ONCE, LOCKED }

    enum class KeyType {
        LETTER, SHIFT_OR_SEP, BACKSPACE, SYMBOLS, GLOBE, COMMA, MODE, SPACE, PERIOD, ENTER
    }

    /** `alt` is the quick-input digit/symbol, typed by swiping up on the key or long-pressing it. */
    class KeyDef(
        val type: KeyType,
        val code: Char = '\u0000',
        val weight: Float = 1f,
        val alt: Char? = null,
        val rect: RectF = RectF()
    )

    /** Per-finger state: the key it went down on, the key it is over now, and gesture state. */
    private class Touch(val origKey: KeyDef, val downX: Float, val downY: Float) {
        var key: KeyDef = origKey
        var swipeAlt = false
        var altFired = false
        /** The globe key was held: the input method picker is open, the tap does nothing. */
        var longFired = false
        /** The space bar slid sideways: it moves the cursor instead of typing a space. */
        var cursorMode = false
        var cursorAnchorX = 0f
    }

    interface Listener {
        fun onLetter(ch: Char, isUpper: Boolean)
        fun onSeparator()
        fun onBackspace(repeat: Boolean, byWord: Boolean)
        fun onBackspaceRelease()
        fun onSpace()
        fun onEnter()
        fun onPunct(ch: Char)
        fun onToggleMode()
        fun onOpenSymbols()
        fun onQuickSymbol(ch: Char)
        /** Space bar slide: move the cursor by [steps] characters (negative = left). */
        fun onCursorMove(steps: Int)
        fun onSwitchIme()
        fun onPickIme()
    }

    var listener: Listener? = null
    var feedback: KeyFeedback? = null
    var previewOverlay: KeyPreviewOverlay? = null
    var keyPreviewEnabled: Boolean = true
    var longPressDelayMs: Long = 300L

    /** Whether to show the switch-input-method (globe) key; the system decides. */
    var showGlobeKey: Boolean = false
        set(value) {
            if (field != value) {
                field = value
                rows = buildRows()
                relayout()
            }
        }

    var isChineseMode: Boolean = true
        set(value) {
            if (field != value) {
                field = value
                if (value) {
                    shiftState = ShiftState.OFF
                    shiftAuto = false
                }
                invalidate()
            }
        }

    var isComposing: Boolean = false
        set(value) {
            if (field != value) {
                field = value
                invalidate()
            }
        }

    var enterLabel: String = "换行"
        set(value) {
            if (field != value) {
                field = value
                invalidate()
            }
        }

    private var shiftState: ShiftState = ShiftState.OFF
    /** The one-shot Shift was set by auto-capitalisation, not by the user. */
    private var shiftAuto = false
    private var lastShiftTapMs: Long = 0L
    private var palette = KeyboardTheme.current(context)

    private fun letterRow(letters: String, alts: String): List<KeyDef> =
        letters.mapIndexed { i, ch -> KeyDef(KeyType.LETTER, ch, 1f, alts[i]) }

    private fun buildRows(): List<List<KeyDef>> = listOf(
        letterRow("qwertyuiop", "1234567890"),
        letterRow("asdfghjkl", "@#$%&-+()"),
        buildList {
            add(KeyDef(KeyType.SHIFT_OR_SEP, '\u0000', 1.5f))
            addAll(letterRow("zxcvbnm", "*\"/:;!?"))
            add(KeyDef(KeyType.BACKSPACE, '\u0000', 1.5f))
        },
        if (showGlobeKey) {
            listOf(
                KeyDef(KeyType.SYMBOLS, '\u0000', 1.35f),
                KeyDef(KeyType.GLOBE, '\u0000', 1.0f),
                KeyDef(KeyType.COMMA, ',', 0.95f),
                KeyDef(KeyType.MODE, '\u0000', 1.1f),
                KeyDef(KeyType.SPACE, ' ', 3.05f),
                KeyDef(KeyType.PERIOD, '.', 0.95f),
                KeyDef(KeyType.ENTER, '\n', 1.6f)
            )
        } else {
            listOf(
                KeyDef(KeyType.SYMBOLS, '\u0000', 1.45f),
                KeyDef(KeyType.COMMA, ',', 0.95f),
                KeyDef(KeyType.MODE, '\u0000', 1.15f),
                KeyDef(KeyType.SPACE, ' ', 3.9f),
                KeyDef(KeyType.PERIOD, '.', 0.95f),
                KeyDef(KeyType.ENTER, '\n', 1.6f)
            )
        }
    )

    private var rows: List<List<KeyDef>> = buildRows()
    private var allKeys: List<KeyDef> = rows.flatten()

    private val touches = mutableMapOf<Int, Touch>()
    private val longPressRunnables = mutableMapOf<Int, Runnable>()
    private val handler = Handler(Looper.getMainLooper())
    private val repeater = KeyRepeater { byWord -> listener?.onBackspace(repeat = true, byWord = byWord) }
    private val a11y = KeyboardAccessibility(this, this)
    private val globeIcon: Drawable? = context.getDrawable(R.drawable.ic_language)?.mutate()

    private val density = resources.displayMetrics.density
    private val swipeThreshold = 20f * density
    /** Sideways slide on the space bar before the cursor starts to move... */
    private val cursorSlop = 14f * density
    /** ...and the distance per character after that. */
    private val cursorStep = 11f * density
    private val keyPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val shadowPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val textPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        textAlign = Paint.Align.CENTER
        typeface = Typeface.create("sans-serif", Typeface.NORMAL)
    }
    private val subTextPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        textAlign = Paint.Align.CENTER
        typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
    }
    private val hintPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        textAlign = Paint.Align.RIGHT
        typeface = Typeface.create("sans-serif", Typeface.NORMAL)
    }
    private val tmpRect = RectF()

    init {
        accessibilityDelegate = a11y
    }

    fun refreshTheme() {
        palette = KeyboardTheme.current(context)
        invalidate()
    }

    fun resetShiftIfOnce() {
        if (shiftState == ShiftState.ONCE) {
            shiftState = ShiftState.OFF
            shiftAuto = false
            invalidate()
        }
    }

    /** English auto-capitalisation: turns a one-shot Shift on or off unless the user set Shift. */
    fun setAutoCaps(on: Boolean) {
        if (isChineseMode) return
        if (on) {
            if (shiftState == ShiftState.OFF) {
                shiftState = ShiftState.ONCE
                shiftAuto = true
                invalidate()
            }
        } else if (shiftAuto && shiftState == ShiftState.ONCE) {
            shiftState = ShiftState.OFF
            shiftAuto = false
            invalidate()
        }
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val w = MeasureSpec.getSize(widthMeasureSpec)
        setMeasuredDimension(w, resolveSize(KeyboardMetrics.bodyHeightPx(context), heightMeasureSpec))
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        layoutKeys(w.toFloat(), h.toFloat())
    }

    private fun relayout() {
        allKeys = rows.flatten()
        touches.clear()
        previewOverlay?.hideAll(this)
        if (width > 0 && height > 0) layoutKeys(width.toFloat(), height.toFloat())
        invalidate()
        a11y.invalidateKeys()
    }

    private fun layoutKeys(width: Float, height: Float) {
        val padH = 4f * density
        val padTop = 6f * density
        val padBottom = 8f * density
        val gapX = 5f * density
        val gapY = 8f * density

        val availH = (height - padTop - padBottom).coerceAtLeast(1f)
        val rowH = (availH - gapY * (rows.size - 1)) / rows.size

        for ((rIdx, row) in rows.withIndex()) {
            val top = padTop + rIdx * (rowH + gapY)
            val bottom = top + rowH
            val totalWeight = row.sumOf { it.weight.toDouble() }.toFloat()

            // Row 2 (asdfghjkl) has half-key side inset like standard QWERTY.
            val sideInset = if (rIdx == 1) (width - 2f * padH) * 0.05f else 0f
            val rowLeft = padH + sideInset
            val rowWidth = (width - 2f * padH - 2f * sideInset).coerceAtLeast(1f)
            val usableW = rowWidth - gapX * (row.size - 1)

            var x = rowLeft
            for (k in row) {
                val kw = usableW * (k.weight / totalWeight)
                k.rect.set(x, top, x + kw, bottom)
                x += kw + gapX
            }
        }
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        // Parents use clipChildren=false, so an unclipped drawColor would flood the whole IME
        // window and paint over the candidate bar. Clip to our own bounds.
        canvas.save()
        canvas.clipRect(0, 0, width, height)
        canvas.drawColor(palette.bg)
        canvas.restore()

        val radius = 6.5f * density
        val shadowOff = 1.2f * density
        val pressedKeys = touches.values.map { it.key }

        for (k in allKeys) {
            val isPressed = pressedKeys.any { it === k }
            val bgColor = when (k.type) {
                KeyType.LETTER, KeyType.SPACE -> if (isPressed) palette.keyPressedBg else palette.keyBg
                KeyType.ENTER -> if (isPressed) palette.accentPressedBg else palette.accentBg
                KeyType.SHIFT_OR_SEP -> {
                    if (shiftState != ShiftState.OFF && !(isChineseMode && isComposing)) {
                        if (isPressed) palette.accentPressedBg else palette.accentBg
                    } else {
                        if (isPressed) palette.funcKeyPressedBg else palette.funcKeyBg
                    }
                }
                else -> if (isPressed) palette.funcKeyPressedBg else palette.funcKeyBg
            }

            // Subtle bottom shadow
            shadowPaint.color = palette.keyShadow
            tmpRect.set(k.rect.left, k.rect.top + shadowOff, k.rect.right, k.rect.bottom + shadowOff)
            canvas.drawRoundRect(tmpRect, radius, radius, shadowPaint)

            keyPaint.color = bgColor
            canvas.drawRoundRect(k.rect, radius, radius, keyPaint)

            drawKeyLabel(canvas, k)
        }
    }

    private fun lettersUpper(): Boolean = (!isChineseMode || !isComposing) && shiftState != ShiftState.OFF

    private fun drawKeyLabel(canvas: Canvas, k: KeyDef) {
        val cx = k.rect.centerX()
        val cy = k.rect.centerY()

        if (k.type == KeyType.GLOBE) {
            val icon = globeIcon ?: return
            val half = (10f * density).toInt()
            icon.setBounds(cx.toInt() - half, cy.toInt() - half, cx.toInt() + half, cy.toInt() + half)
            icon.setTint(palette.keyText)
            icon.draw(canvas)
            return
        }

        val (label, sizeSp, color) = when (k.type) {
            KeyType.LETTER -> {
                val ch = if (lettersUpper()) k.code.uppercaseChar() else k.code
                Triple(ch.toString(), 20f, palette.keyText)
            }
            KeyType.SHIFT_OR_SEP -> {
                if (isChineseMode && isComposing) {
                    Triple("分词'", 13f, palette.keyText)
                } else {
                    val sym = when (shiftState) {
                        ShiftState.OFF -> "⇧"
                        ShiftState.ONCE -> "⬆"
                        ShiftState.LOCKED -> "⇪"
                    }
                    val col = if (shiftState != ShiftState.OFF) palette.accentText else palette.keyText
                    Triple(sym, 18f, col)
                }
            }
            KeyType.BACKSPACE -> Triple("⌫", 18f, palette.keyText)
            KeyType.SYMBOLS -> Triple("?123", 13.5f, palette.keyText)
            KeyType.COMMA -> Triple(if (isChineseMode) "，" else ",", 18f, palette.keyText)
            KeyType.MODE -> Triple(if (isChineseMode) "中/En" else "En/中", 13f, palette.keyText)
            KeyType.SPACE -> Triple(if (isChineseMode) "空格" else "Space", 13.5f, palette.subText)
            KeyType.PERIOD -> Triple(if (isChineseMode) "。" else ".", 18f, palette.keyText)
            KeyType.ENTER -> Triple(enterLabel, 14.5f, palette.accentText)
            KeyType.GLOBE -> Triple("", 13f, palette.keyText)
        }

        val paint = if (k.type == KeyType.LETTER || k.type == KeyType.COMMA || k.type == KeyType.PERIOD) {
            textPaint
        } else {
            subTextPaint
        }
        paint.color = color
        paint.textSize = sizeSp * density
        val fm = paint.fontMetrics
        val baseline = cy - (fm.ascent + fm.descent) / 2f
        canvas.drawText(label, cx, baseline, paint)

        val alt = k.alt
        if (alt != null) {
            hintPaint.color = palette.subText
            hintPaint.textSize = 10.5f * density
            canvas.drawText(
                alt.toString(),
                k.rect.right - 4.5f * density,
                k.rect.top + 3f * density - hintPaint.fontMetrics.ascent,
                hintPaint
            )
        }
    }

    /** Preview bubble above the key under [pid]: the letter, or the quick symbol being chosen. */
    private fun updatePreview(pid: Int, t: Touch) {
        val overlay = previewOverlay ?: return
        val k = t.key
        val alt = k.alt
        when {
            k.type != KeyType.LETTER || t.cursorMode -> overlay.hide(this, pid)
            (t.swipeAlt || t.altFired) && alt != null -> overlay.show(this, pid, k.rect, alt.toString(), true)
            keyPreviewEnabled -> {
                val ch = if (lettersUpper()) k.code.uppercaseChar() else k.code
                overlay.show(this, pid, k.rect, ch.toString(), false)
            }
            else -> overlay.hide(this, pid)
        }
    }

    private fun findKeyAt(x: Float, y: Float): KeyDef? {
        for (k in allKeys) {
            if (k.rect.contains(x, y)) return k
        }
        // Fallback to nearest key so edge taps between keys never get dropped.
        var best: KeyDef? = null
        var bestDist = Float.MAX_VALUE
        for (k in allKeys) {
            val dx = (x - k.rect.centerX())
            val dy = (y - k.rect.centerY())
            val d = dx * dx + dy * dy
            if (d < bestDist) {
                bestDist = d
                best = k
            }
        }
        return best
    }

    private fun soundFor(k: KeyDef): KeyFeedback.Sound = when (k.type) {
        KeyType.BACKSPACE -> KeyFeedback.Sound.DELETE
        KeyType.SPACE -> KeyFeedback.Sound.SPACE
        KeyType.ENTER -> KeyFeedback.Sound.RETURN
        else -> KeyFeedback.Sound.STANDARD
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                val idx = event.actionIndex
                val pid = event.getPointerId(idx)
                val x = event.getX(idx)
                val y = event.getY(idx)
                val key = findKeyAt(x, y) ?: return true

                // Fast two-thumb typing: if another letter pointer is still down, commit it immediately.
                if (key.type == KeyType.LETTER && touches.isNotEmpty()) {
                    for ((oldPid, old) in touches.entries.toList()) {
                        if (old.key.type == KeyType.LETTER) {
                            touches.remove(oldPid)
                            cancelLongPress(oldPid)
                            previewOverlay?.hide(this, oldPid)
                            commitTouch(old)
                        }
                    }
                }

                val touch = Touch(key, x, y)
                touches[pid] = touch
                feedback?.keyDown(this, soundFor(key))

                when {
                    key.type == KeyType.BACKSPACE -> {
                        listener?.onBackspace(repeat = false, byWord = false)
                        repeater.initialDelayMs = longPressDelayMs + 100L
                        repeater.start()
                    }
                    key.type == KeyType.LETTER && key.alt != null -> scheduleLongPress(pid, touch)
                    key.type == KeyType.GLOBE -> scheduleLongPress(pid, touch)
                }
                updatePreview(pid, touch)
                invalidate()
                return true
            }

            MotionEvent.ACTION_MOVE -> {
                var changed = false
                for (i in 0 until event.pointerCount) {
                    val pid = event.getPointerId(i)
                    val t = touches[pid] ?: continue
                    if (t.key.type == KeyType.BACKSPACE || t.altFired || t.longFired) continue
                    val x = event.getX(i)
                    val y = event.getY(i)
                    val dx = x - t.downX
                    val dy = y - t.downY

                    // Space bar slid sideways: move the cursor (not while composing).
                    if (t.origKey.type == KeyType.SPACE && !isComposing) {
                        if (!t.cursorMode && abs(dx) > cursorSlop) {
                            t.cursorMode = true
                            t.cursorAnchorX = x
                            t.key = t.origKey
                            changed = true
                        }
                        if (t.cursorMode) {
                            val steps = ((x - t.cursorAnchorX) / cursorStep).toInt()
                            if (steps != 0) {
                                t.cursorAnchorX += steps * cursorStep
                                listener?.onCursorMove(steps)
                            }
                            continue
                        }
                    }

                    // Swipe up on a letter key selects its quick symbol (committed on release).
                    val orig = t.origKey
                    if (orig.type == KeyType.LETTER && orig.alt != null &&
                        dy < -swipeThreshold && abs(dx) < orig.rect.width()
                    ) {
                        if (!t.swipeAlt) {
                            t.swipeAlt = true
                            t.key = orig
                            cancelLongPress(pid)
                            updatePreview(pid, t)
                            changed = true
                        }
                        continue
                    }
                    if (t.swipeAlt) {
                        if (dy < -swipeThreshold * 0.6f) continue // hysteresis
                        t.swipeAlt = false
                        updatePreview(pid, t)
                        changed = true
                    }

                    val next = findKeyAt(x, y)
                    if (next != null && next !== t.key) {
                        t.key = next
                        cancelLongPress(pid)
                        updatePreview(pid, t)
                        changed = true
                    }
                }
                if (changed) invalidate()
                return true
            }

            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> {
                val idx = event.actionIndex
                val pid = event.getPointerId(idx)
                cancelLongPress(pid)
                previewOverlay?.hide(this, pid)
                val t = touches.remove(pid)
                if (t != null) {
                    if (t.key.type == KeyType.BACKSPACE) {
                        stopBackspaceRepeat()
                    } else {
                        commitTouch(t)
                    }
                }
                invalidate()
                return true
            }

            MotionEvent.ACTION_CANCEL -> {
                cancelAllTouches()
                return true
            }
        }
        return super.onTouchEvent(event)
    }

    private fun cancelAllTouches() {
        val hadBackspace = touches.values.any { it.key.type == KeyType.BACKSPACE }
        touches.clear()
        for (r in longPressRunnables.values) handler.removeCallbacks(r)
        longPressRunnables.clear()
        repeater.stop()
        if (hadBackspace) listener?.onBackspaceRelease()
        previewOverlay?.hideAll(this)
        invalidate()
    }

    override fun onDetachedFromWindow() {
        super.onDetachedFromWindow()
        cancelAllTouches()
    }

    override fun onVisibilityChanged(changedView: View, visibility: Int) {
        super.onVisibilityChanged(changedView, visibility)
        if (visibility != VISIBLE && touches.isNotEmpty()) cancelAllTouches()
    }

    private fun commitTouch(t: Touch) {
        val alt = t.key.alt
        when {
            t.altFired || t.longFired || t.cursorMode -> Unit // already handled while held
            t.swipeAlt && alt != null -> listener?.onQuickSymbol(alt)
            else -> fireKey(t.key)
        }
    }

    private fun scheduleLongPress(pid: Int, touch: Touch) {
        cancelLongPress(pid)
        val r = Runnable {
            longPressRunnables.remove(pid)
            if (touches[pid] !== touch || touch.key !== touch.origKey || touch.swipeAlt || touch.cursorMode) {
                return@Runnable
            }
            if (touch.origKey.type == KeyType.GLOBE) {
                touch.longFired = true
                feedback?.longPress(this)
                listener?.onPickIme()
                return@Runnable
            }
            val alt = touch.origKey.alt
            if (touch.altFired || alt == null) return@Runnable
            touch.altFired = true
            feedback?.longPress(this)
            listener?.onQuickSymbol(alt)
            updatePreview(pid, touch)
            invalidate()
        }
        longPressRunnables[pid] = r
        handler.postDelayed(r, longPressDelayMs)
    }

    private fun cancelLongPress(pid: Int) {
        longPressRunnables.remove(pid)?.let { handler.removeCallbacks(it) }
    }

    private fun stopBackspaceRepeat() {
        repeater.stop()
        listener?.onBackspaceRelease()
    }

    private fun fireKey(k: KeyDef) {
        when (k.type) {
            KeyType.LETTER -> {
                listener?.onLetter(k.code, lettersUpper())
                if (shiftState == ShiftState.ONCE) {
                    shiftState = ShiftState.OFF
                    shiftAuto = false
                }
            }
            KeyType.SHIFT_OR_SEP -> {
                if (isChineseMode && isComposing) {
                    listener?.onSeparator()
                } else {
                    val now = System.currentTimeMillis()
                    shiftState = when (shiftState) {
                        ShiftState.OFF -> ShiftState.ONCE
                        // A one-shot Shift from auto-capitalisation: a tap turns it off.
                        ShiftState.ONCE -> if (!shiftAuto && now - lastShiftTapMs < 350L) ShiftState.LOCKED else ShiftState.OFF
                        ShiftState.LOCKED -> ShiftState.OFF
                    }
                    shiftAuto = false
                    lastShiftTapMs = now
                    invalidate()
                }
            }
            KeyType.BACKSPACE -> Unit // already fired on press
            KeyType.SYMBOLS -> listener?.onOpenSymbols()
            KeyType.GLOBE -> listener?.onSwitchIme()
            KeyType.COMMA -> listener?.onPunct(',')
            KeyType.MODE -> listener?.onToggleMode()
            KeyType.SPACE -> listener?.onSpace()
            KeyType.PERIOD -> listener?.onPunct('.')
            KeyType.ENTER -> listener?.onEnter()
        }
    }

    // ------------------------------------------------------------------ accessibility

    override fun dispatchHoverEvent(event: MotionEvent): Boolean =
        a11y.dispatchHoverEvent(event) || super.dispatchHoverEvent(event)

    override fun virtualKeyCount(): Int = allKeys.size

    override fun virtualKeyBounds(index: Int, out: RectF): Boolean {
        val k = allKeys.getOrNull(index) ?: return false
        out.set(k.rect)
        return !out.isEmpty
    }

    override fun virtualKeyDescription(index: Int): CharSequence {
        val k = allKeys.getOrNull(index) ?: return ""
        return when (k.type) {
            KeyType.LETTER -> (if (lettersUpper()) k.code.uppercaseChar() else k.code).toString()
            KeyType.SHIFT_OR_SEP -> when {
                isChineseMode && isComposing -> "分词"
                shiftState == ShiftState.LOCKED -> "大写锁定"
                shiftState == ShiftState.ONCE -> "Shift，已开启"
                else -> "Shift"
            }
            KeyType.BACKSPACE -> "删除"
            KeyType.SYMBOLS -> "符号和数字"
            KeyType.GLOBE -> "切换输入法"
            KeyType.COMMA -> "逗号"
            KeyType.MODE -> if (isChineseMode) "中文，点按切换到英文" else "英文，点按切换到中文"
            KeyType.SPACE -> "空格"
            KeyType.PERIOD -> "句号"
            KeyType.ENTER -> enterLabel
        }
    }

    override fun performVirtualKey(index: Int) {
        val k = allKeys.getOrNull(index) ?: return
        if (k.type == KeyType.BACKSPACE) {
            listener?.onBackspace(repeat = false, byWord = false)
            listener?.onBackspaceRelease()
        } else {
            fireKey(k)
        }
        invalidate()
    }
}
