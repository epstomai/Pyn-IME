package com.pyn.ime

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.Typeface
import android.view.MotionEvent
import android.view.View

class SymbolKeyboardView(context: Context) : View(context), VirtualKeyHost {

    enum class SymKeyType { TEXT, PAGE_TOGGLE, BACKSPACE, BACK_TO_ABC, EMOJI, SPACE, ENTER }

    class SymKey(
        val type: SymKeyType,
        val label: String,
        val output: String = label,
        val weight: Float = 1f,
        val rect: RectF = RectF()
    )

    interface Listener {
        fun onSymbol(text: String)
        fun onBackspace(repeat: Boolean, byWord: Boolean)
        fun onBackspaceRelease()
        fun onSpace()
        fun onEnter()
        fun onBackToLetters()
        fun onOpenEmoji()
    }

    /** Per-finger state: like the letter keyboard, several fingers can type at once. */
    private class Touch(var key: SymKey)

    var listener: Listener? = null
    var feedback: KeyFeedback? = null
    var previewOverlay: KeyPreviewOverlay? = null
    var keyPreviewEnabled: Boolean = true
    var longPressDelayMs: Long = 300L

    var isChineseMode: Boolean = true
        set(value) {
            if (field != value) {
                field = value
                rebuildLayout()
            }
        }

    var enterLabel: String = "换行"
        set(value) {
            if (field != value) {
                field = value
                invalidate()
            }
        }

    private var pageIndex: Int = 0
    private var palette = KeyboardTheme.current(context)
    private var rows: List<List<SymKey>> = emptyList()
    private var allKeys: List<SymKey> = emptyList()
    private val touches = HashMap<Int, Touch>()
    private val repeater = KeyRepeater { byWord -> listener?.onBackspace(repeat = true, byWord = byWord) }
    private val a11y = KeyboardAccessibility(this, this)

    private val density = resources.displayMetrics.density
    private val keyPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val shadowPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val textPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        textAlign = Paint.Align.CENTER
        typeface = Typeface.create("sans-serif", Typeface.NORMAL)
    }
    private val tmpRect = RectF()

    init {
        accessibilityDelegate = a11y
        rebuildLayout()
    }

    fun refreshTheme() {
        palette = KeyboardTheme.current(context)
        invalidate()
    }

    fun resetPage() {
        pageIndex = 0
        rebuildLayout()
    }

    private fun buildRows(): List<List<SymKey>> {
        val r1 = listOf("1", "2", "3", "4", "5", "6", "7", "8", "9", "0")
            .map { SymKey(SymKeyType.TEXT, it) }

        val r2List = if (pageIndex == 0) {
            if (isChineseMode) {
                listOf("，", "。", "？", "！", "：", "；", "、", "“", "”", "-")
            } else {
                listOf("@", "#", "$", "_", "&", "-", "+", "(", ")", "/")
            }
        } else {
            listOf("~", "`", "|", "•", "√", "π", "÷", "×", "¥", "€")
        }
        val r2 = r2List.map { SymKey(SymKeyType.TEXT, it) }

        val r3List = if (pageIndex == 0) {
            if (isChineseMode) {
                listOf("（", "）", "《", "》", "【", "】", "……")
            } else {
                listOf("*", "\"", "'", ":", ";", "!", "?")
            }
        } else {
            listOf("^", "°", "=", "{", "}", "\\", "%")
        }
        val r3 = buildList {
            add(SymKey(SymKeyType.PAGE_TOGGLE, if (pageIndex == 0) "1/2" else "2/2", "", 1.5f))
            r3List.forEach { add(SymKey(SymKeyType.TEXT, it)) }
            add(SymKey(SymKeyType.BACKSPACE, "⌫", "", 1.5f))
        }

        val comma = if (isChineseMode) "，" else ","
        val period = if (isChineseMode) "。" else "."
        val r4 = listOf(
            SymKey(SymKeyType.BACK_TO_ABC, "返回", "", 1.4f),
            SymKey(SymKeyType.EMOJI, "☺", "", 1.0f),
            SymKey(SymKeyType.TEXT, comma, comma, 1.0f),
            SymKey(SymKeyType.SPACE, "空格", " ", 3.6f),
            SymKey(SymKeyType.TEXT, period, period, 1.0f),
            SymKey(SymKeyType.ENTER, enterLabel, "\n", 1.7f)
        )
        return listOf(r1, r2, r3, r4)
    }

    private fun rebuildLayout() {
        rows = buildRows()
        allKeys = rows.flatten()
        touches.clear()
        previewOverlay?.hideAll(this)
        if (width > 0 && height > 0) {
            layoutKeys(width.toFloat(), height.toFloat())
        }
        invalidate()
        a11y.invalidateKeys()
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
        val gapX = 5f * density
        val gapY = 8f * density

        val availH = (height - padTop - padBottom).coerceAtLeast(1f)
        val rowH = (availH - gapY * (rows.size - 1)) / rows.size

        for ((rIdx, row) in rows.withIndex()) {
            val top = padTop + rIdx * (rowH + gapY)
            val bottom = top + rowH
            val totalWeight = row.sumOf { it.weight.toDouble() }.toFloat()
            val rowWidth = (width - 2f * padH).coerceAtLeast(1f)
            val usableW = rowWidth - gapX * (row.size - 1)
            var x = padH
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
        val pressed = touches.values.map { it.key }

        for (k in allKeys) {
            val isPressed = pressed.any { it === k }
            val bg = when (k.type) {
                SymKeyType.TEXT, SymKeyType.SPACE -> if (isPressed) palette.keyPressedBg else palette.keyBg
                SymKeyType.ENTER -> if (isPressed) palette.accentPressedBg else palette.accentBg
                else -> if (isPressed) palette.funcKeyPressedBg else palette.funcKeyBg
            }
            shadowPaint.color = palette.keyShadow
            tmpRect.set(k.rect.left, k.rect.top + shadowOff, k.rect.right, k.rect.bottom + shadowOff)
            canvas.drawRoundRect(tmpRect, radius, radius, shadowPaint)

            keyPaint.color = bg
            canvas.drawRoundRect(k.rect, radius, radius, keyPaint)

            val label = if (k.type == SymKeyType.ENTER) enterLabel else k.label
            textPaint.color = when (k.type) {
                SymKeyType.ENTER -> palette.accentText
                SymKeyType.SPACE -> palette.subText
                else -> palette.keyText
            }
            textPaint.textSize = when (k.type) {
                SymKeyType.TEXT -> 18f * density
                SymKeyType.BACKSPACE, SymKeyType.EMOJI -> 18f * density
                else -> 14f * density
            }
            val fm = textPaint.fontMetrics
            canvas.drawText(label, k.rect.centerX(), k.rect.centerY() - (fm.ascent + fm.descent) / 2f, textPaint)
        }
    }

    private fun findKeyAt(x: Float, y: Float): SymKey? {
        allKeys.firstOrNull { it.rect.contains(x, y) }?.let { return it }
        // Between keys: the nearest one, so edge taps are never dropped.
        return allKeys.minByOrNull {
            val dx = x - it.rect.centerX()
            val dy = y - it.rect.centerY()
            dx * dx + dy * dy
        }
    }

    private fun updatePreview(pid: Int, k: SymKey) {
        val overlay = previewOverlay ?: return
        if (keyPreviewEnabled && k.type == SymKeyType.TEXT) {
            overlay.show(this, pid, k.rect, k.label, false)
        } else {
            overlay.hide(this, pid)
        }
    }

    private fun soundFor(k: SymKey): KeyFeedback.Sound = when (k.type) {
        SymKeyType.BACKSPACE -> KeyFeedback.Sound.DELETE
        SymKeyType.SPACE -> KeyFeedback.Sound.SPACE
        SymKeyType.ENTER -> KeyFeedback.Sound.RETURN
        else -> KeyFeedback.Sound.STANDARD
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                val idx = event.actionIndex
                val pid = event.getPointerId(idx)
                val k = findKeyAt(event.getX(idx), event.getY(idx)) ?: return true
                // Fast alternate typing: a new finger types the symbols other fingers still hold.
                if (k.type == SymKeyType.TEXT || k.type == SymKeyType.SPACE) {
                    for ((otherPid, other) in touches.entries.toList()) {
                        if (other.key.type == SymKeyType.TEXT || other.key.type == SymKeyType.SPACE) {
                            touches.remove(otherPid)
                            previewOverlay?.hide(this, otherPid)
                            fire(other.key)
                        }
                    }
                }
                touches[pid] = Touch(k)
                feedback?.keyDown(this, soundFor(k))
                if (k.type == SymKeyType.BACKSPACE) {
                    listener?.onBackspace(repeat = false, byWord = false)
                    repeater.initialDelayMs = longPressDelayMs + 100L
                    repeater.start()
                }
                updatePreview(pid, k)
                invalidate()
                return true
            }
            MotionEvent.ACTION_MOVE -> {
                var changed = false
                for (i in 0 until event.pointerCount) {
                    val pid = event.getPointerId(i)
                    val t = touches[pid] ?: continue
                    if (t.key.type == SymKeyType.BACKSPACE) continue
                    val next = findKeyAt(event.getX(i), event.getY(i))
                    if (next != null && next !== t.key && next.type != SymKeyType.BACKSPACE) {
                        t.key = next
                        updatePreview(pid, next)
                        changed = true
                    }
                }
                if (changed) invalidate()
                return true
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> {
                val pid = event.getPointerId(event.actionIndex)
                previewOverlay?.hide(this, pid)
                val t = touches.remove(pid)
                if (t != null) {
                    if (t.key.type == SymKeyType.BACKSPACE) stopBackspaceRepeat() else fire(t.key)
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
        val hadBackspace = touches.values.any { it.key.type == SymKeyType.BACKSPACE }
        touches.clear()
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

    private fun stopBackspaceRepeat() {
        repeater.stop()
        listener?.onBackspaceRelease()
    }

    private fun fire(k: SymKey) {
        when (k.type) {
            SymKeyType.TEXT -> listener?.onSymbol(k.output)
            SymKeyType.PAGE_TOGGLE -> {
                pageIndex = (pageIndex + 1) % 2
                rebuildLayout()
            }
            SymKeyType.BACKSPACE -> Unit // fired on press
            SymKeyType.BACK_TO_ABC -> listener?.onBackToLetters()
            SymKeyType.EMOJI -> listener?.onOpenEmoji()
            SymKeyType.SPACE -> listener?.onSpace()
            SymKeyType.ENTER -> listener?.onEnter()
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
            SymKeyType.TEXT -> k.label
            SymKeyType.PAGE_TOGGLE -> "更多符号，第 ${pageIndex + 1} 页，共 2 页"
            SymKeyType.BACKSPACE -> "删除"
            SymKeyType.BACK_TO_ABC -> "返回字母键盘"
            SymKeyType.EMOJI -> "表情"
            SymKeyType.SPACE -> "空格"
            SymKeyType.ENTER -> enterLabel
        }
    }

    override fun performVirtualKey(index: Int) {
        val k = allKeys.getOrNull(index) ?: return
        if (k.type == SymKeyType.BACKSPACE) {
            listener?.onBackspace(repeat = false, byWord = false)
            listener?.onBackspaceRelease()
        } else {
            fire(k)
        }
    }
}
