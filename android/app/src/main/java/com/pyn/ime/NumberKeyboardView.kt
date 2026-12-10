package com.pyn.ime

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.Typeface
import android.text.InputType
import android.view.MotionEvent
import android.view.View
import android.view.inputmethod.EditorInfo

/**
 * Keypad for number, phone and date / time fields: big digits, Backspace, Enter, only the symbols
 * the field accepts, and a key back to the full keyboard.
 *
 * ```
 *  number:            phone / date / time:
 *  1  2  3  ⌫          +  1  2  3  ⌫
 *  4  5  6  ABC        -  4  5  6  ABC
 *  7  8  9  ↵          ,  7  8  9  ↵
 *  -  0  .  ↵          ␣  *  0  #  ↵
 * ```
 */
class NumberKeyboardView(context: Context) : View(context), VirtualKeyHost {

    enum class KeyType { TEXT, BACKSPACE, ENTER, LETTERS }

    class NumKey(
        val type: KeyType,
        val label: String,
        val output: String,
        val col: Int,
        val row: Int,
        val colSpan: Int = 1,
        val rowSpan: Int = 1,
        val spoken: String = label
    ) {
        val rect = RectF()
    }

    interface Listener {
        fun onText(text: String)
        fun onBackspace(repeat: Boolean, byWord: Boolean)
        fun onBackspaceRelease()
        fun onEnter()
        fun onSwitchToLetters()
    }

    private class Touch(var key: NumKey)

    var listener: Listener? = null
    var feedback: KeyFeedback? = null
    var longPressDelayMs: Long = 300L

    var enterLabel: String = "完成"
        set(value) {
            if (field != value) {
                field = value
                invalidate()
            }
        }

    private var palette = KeyboardTheme.current(context)
    private var keys: List<NumKey> = emptyList()
    private var colWeights = floatArrayOf(1f)
    private val touches = HashMap<Int, Touch>()
    private val repeater = KeyRepeater { byWord -> listener?.onBackspace(repeat = true, byWord = byWord) }
    private val a11y = KeyboardAccessibility(this, this)

    private val density = resources.displayMetrics.density
    private val keyPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val textPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        textAlign = Paint.Align.CENTER
        typeface = Typeface.create("sans-serif", Typeface.NORMAL)
    }
    private val tmpRect = RectF()

    init {
        accessibilityDelegate = a11y
        configure(null)
    }

    fun refreshTheme() {
        palette = KeyboardTheme.current(context)
        invalidate()
    }

    /** Chooses the extra symbols for the field: phone, signed / decimal number, date or time. */
    fun configure(info: EditorInfo?) {
        val type = info?.inputType ?: InputType.TYPE_CLASS_NUMBER
        val variation = type and InputType.TYPE_MASK_VARIATION
        val left: List<String>
        var beside0: Pair<String?, String?> = null to null
        when (type and InputType.TYPE_MASK_CLASS) {
            InputType.TYPE_CLASS_PHONE -> {
                left = listOf("+", "-", ",", " ")
                beside0 = "*" to "#"
            }
            InputType.TYPE_CLASS_DATETIME -> left = when (variation) {
                InputType.TYPE_DATETIME_VARIATION_DATE -> listOf("-", "/", ".", " ")
                InputType.TYPE_DATETIME_VARIATION_TIME -> listOf(":", " ", ".", "-")
                else -> listOf("-", "/", ":", " ")
            }
            else -> {
                left = emptyList()
                val signed = (type and InputType.TYPE_NUMBER_FLAG_SIGNED) != 0
                val decimal = (type and InputType.TYPE_NUMBER_FLAG_DECIMAL) != 0
                beside0 = (if (signed) "-" else null) to (if (decimal) "." else null)
            }
        }
        keys = buildKeys(left, beside0.first, beside0.second)
        colWeights = if (left.isEmpty()) {
            floatArrayOf(1.35f, 1.35f, 1.35f, 1.25f)
        } else {
            floatArrayOf(1f, 1.35f, 1.35f, 1.35f, 1.25f)
        }
        touches.clear()
        repeater.stop()
        if (width > 0 && height > 0) layoutKeys(width.toFloat(), height.toFloat())
        invalidate()
        a11y.invalidateKeys()
    }

    private fun buildKeys(left: List<String>, b0: String?, b1: String?): List<NumKey> {
        val c0 = if (left.isEmpty()) 0 else 1
        val list = ArrayList<NumKey>()
        left.forEachIndexed { row, sym -> list += symbolKey(sym, 0, row) }
        for (i in 0 until 9) {
            val d = ('1' + i).toString()
            list += NumKey(KeyType.TEXT, d, d, c0 + i % 3, i / 3)
        }
        // The 0 key widens over the cells next to it that the field has no symbol for.
        val zeroStart = if (b0 != null) c0 + 1 else c0
        val zeroEnd = if (b1 != null) c0 + 1 else c0 + 2
        if (b0 != null) list += symbolKey(b0, c0, 3)
        list += NumKey(KeyType.TEXT, "0", "0", zeroStart, 3, colSpan = zeroEnd - zeroStart + 1)
        if (b1 != null) list += symbolKey(b1, c0 + 2, 3)
        val rc = c0 + 3
        list += NumKey(KeyType.BACKSPACE, "⌫", "", rc, 0, spoken = "删除")
        list += NumKey(KeyType.LETTERS, "ABC", "", rc, 1, spoken = "切换到全键盘")
        list += NumKey(KeyType.ENTER, "", "\n", rc, 2, rowSpan = 2, spoken = "回车")
        return list
    }

    private fun symbolKey(sym: String, col: Int, row: Int): NumKey {
        val spoken = when (sym) {
            " " -> "空格"
            "+" -> "加号"
            "-" -> "减号"
            "*" -> "星号"
            "#" -> "井号"
            "," -> "逗号"
            "." -> "点"
            "/" -> "斜杠"
            ":" -> "冒号"
            else -> sym
        }
        val label = if (sym == " ") "空格" else sym
        return NumKey(KeyType.TEXT, label, sym, col, row, spoken = spoken)
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val w = MeasureSpec.getSize(widthMeasureSpec)
        setMeasuredDimension(w, resolveSize(KeyboardMetrics.bodyHeightPx(context), heightMeasureSpec))
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        layoutKeys(w.toFloat(), h.toFloat())
    }

    private fun layoutKeys(width: Float, height: Float) {
        val padH = 4f * density
        val padTop = 6f * density
        val padBottom = 8f * density
        val gapX = 6f * density
        val gapY = 7f * density
        val cols = colWeights.size
        val rows = 4
        val usableW = (width - 2f * padH - gapX * (cols - 1)).coerceAtLeast(1f)
        val totalWeight = colWeights.sum()
        val colLeft = FloatArray(cols)
        val colRight = FloatArray(cols)
        var x = padH
        for (c in 0 until cols) {
            colLeft[c] = x
            colRight[c] = x + usableW * colWeights[c] / totalWeight
            x = colRight[c] + gapX
        }
        val rowH = ((height - padTop - padBottom - gapY * (rows - 1)) / rows).coerceAtLeast(1f)
        for (k in keys) {
            val lastCol = (k.col + k.colSpan - 1).coerceAtMost(cols - 1)
            val lastRow = (k.row + k.rowSpan - 1).coerceAtMost(rows - 1)
            k.rect.set(
                colLeft[k.col.coerceAtMost(cols - 1)],
                padTop + k.row * (rowH + gapY),
                colRight[lastCol],
                padTop + lastRow * (rowH + gapY) + rowH
            )
        }
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        // Parents use clipChildren=false: clip the background to our own bounds.
        canvas.save()
        canvas.clipRect(0, 0, width, height)
        canvas.drawColor(palette.bg)
        canvas.restore()

        val radius = 6.5f * density
        val shadowOff = 1.2f * density
        val pressed = touches.values.map { it.key }
        for (k in keys) {
            val isPressed = pressed.any { it === k }
            val isDigit = k.type == KeyType.TEXT && k.output.length == 1 && k.output[0].isDigit()
            keyPaint.color = when {
                k.type == KeyType.ENTER -> if (isPressed) palette.accentPressedBg else palette.accentBg
                isDigit -> if (isPressed) palette.keyPressedBg else palette.keyBg
                else -> if (isPressed) palette.funcKeyPressedBg else palette.funcKeyBg
            }
            val bg = keyPaint.color
            keyPaint.color = palette.keyShadow
            tmpRect.set(k.rect.left, k.rect.top + shadowOff, k.rect.right, k.rect.bottom + shadowOff)
            canvas.drawRoundRect(tmpRect, radius, radius, keyPaint)
            keyPaint.color = bg
            canvas.drawRoundRect(k.rect, radius, radius, keyPaint)

            val label = if (k.type == KeyType.ENTER) enterLabel else k.label
            textPaint.color = if (k.type == KeyType.ENTER) palette.accentText else palette.keyText
            textPaint.textSize = density * when {
                isDigit -> 26f
                k.type == KeyType.BACKSPACE -> 22f
                k.type == KeyType.TEXT && label.length == 1 -> 22f
                else -> 15f
            }
            val fm = textPaint.fontMetrics
            canvas.drawText(label, k.rect.centerX(), k.rect.centerY() - (fm.ascent + fm.descent) / 2f, textPaint)
        }
    }

    private fun keyAt(x: Float, y: Float): NumKey? {
        keys.firstOrNull { it.rect.contains(x, y) }?.let { return it }
        // Between keys: the nearest one, so edge taps are never dropped.
        return keys.minByOrNull {
            val dx = x - it.rect.centerX()
            val dy = y - it.rect.centerY()
            dx * dx + dy * dy
        }
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                val idx = event.actionIndex
                val pid = event.getPointerId(idx)
                val key = keyAt(event.getX(idx), event.getY(idx)) ?: return true
                // Fast typing: a new finger types the keys other fingers still hold.
                if (key.type == KeyType.TEXT) {
                    for ((otherPid, other) in touches.entries.toList()) {
                        if (other.key.type == KeyType.TEXT) {
                            touches.remove(otherPid)
                            fire(other.key)
                        }
                    }
                }
                touches[pid] = Touch(key)
                feedback?.keyDown(this, soundFor(key))
                if (key.type == KeyType.BACKSPACE) {
                    listener?.onBackspace(repeat = false, byWord = false)
                    repeater.initialDelayMs = longPressDelayMs + 100L
                    repeater.start()
                }
                invalidate()
            }
            MotionEvent.ACTION_MOVE -> {
                var changed = false
                for (i in 0 until event.pointerCount) {
                    val t = touches[event.getPointerId(i)] ?: continue
                    if (t.key.type == KeyType.BACKSPACE) continue
                    val next = keyAt(event.getX(i), event.getY(i))
                    if (next != null && next !== t.key && next.type != KeyType.BACKSPACE) {
                        t.key = next
                        changed = true
                    }
                }
                if (changed) invalidate()
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> {
                val t = touches.remove(event.getPointerId(event.actionIndex))
                if (t != null) {
                    if (t.key.type == KeyType.BACKSPACE) stopRepeat() else fire(t.key)
                }
                invalidate()
            }
            MotionEvent.ACTION_CANCEL -> {
                touches.clear()
                stopRepeat()
                invalidate()
            }
        }
        return true
    }

    private fun stopRepeat() {
        repeater.stop()
        listener?.onBackspaceRelease()
    }

    private fun soundFor(k: NumKey): KeyFeedback.Sound = when {
        k.type == KeyType.BACKSPACE -> KeyFeedback.Sound.DELETE
        k.type == KeyType.ENTER -> KeyFeedback.Sound.RETURN
        k.output == " " -> KeyFeedback.Sound.SPACE
        else -> KeyFeedback.Sound.STANDARD
    }

    private fun fire(k: NumKey) {
        when (k.type) {
            KeyType.TEXT -> listener?.onText(k.output)
            KeyType.ENTER -> listener?.onEnter()
            KeyType.LETTERS -> listener?.onSwitchToLetters()
            KeyType.BACKSPACE -> Unit // fired on press
        }
    }

    override fun onDetachedFromWindow() {
        super.onDetachedFromWindow()
        touches.clear()
        repeater.stop()
    }

    override fun dispatchHoverEvent(event: MotionEvent): Boolean =
        a11y.dispatchHoverEvent(event) || super.dispatchHoverEvent(event)

    override fun virtualKeyCount(): Int = keys.size

    override fun virtualKeyBounds(index: Int, out: RectF): Boolean {
        val k = keys.getOrNull(index) ?: return false
        out.set(k.rect)
        return !out.isEmpty
    }

    override fun virtualKeyDescription(index: Int): CharSequence {
        val k = keys.getOrNull(index) ?: return ""
        return if (k.type == KeyType.ENTER) enterLabel else k.spoken
    }

    override fun performVirtualKey(index: Int) {
        val k = keys.getOrNull(index) ?: return
        if (k.type == KeyType.BACKSPACE) {
            listener?.onBackspace(repeat = false, byWord = false)
            listener?.onBackspaceRelease()
        } else {
            fire(k)
        }
    }
}
