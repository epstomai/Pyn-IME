package com.pyn.ime

import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.RectF
import android.graphics.Typeface
import android.view.MotionEvent
import android.view.View

/**
 * Draws key previews above their keys, on top of the whole keyboard window (candidate bar
 * included), so a preview is never hidden under the finger, even for the top row.
 * Takes no touches and no accessibility focus.
 */
class KeyPreviewOverlay(context: Context) : View(context) {

    private data class Owner(val source: View, val pointerId: Int)

    private class Bubble(val rect: RectF, var label: String, var highlight: Boolean)

    private val density = resources.displayMetrics.density
    private val bubbles = LinkedHashMap<Owner, Bubble>()
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val textPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        textAlign = Paint.Align.CENTER
        typeface = Typeface.create("sans-serif", Typeface.NORMAL)
    }
    private val shadowRect = RectF()
    private val ownLoc = IntArray(2)
    private val srcLoc = IntArray(2)

    var palette: KeyboardPalette = KeyboardTheme.current(context)
        set(value) {
            field = value
            invalidate()
        }

    init {
        isClickable = false
        isFocusable = false
        importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO
        setWillNotDraw(false)
    }

    /** Shows or moves the preview for [pointerId] of [source], for a key at [keyRect] in [source]. */
    fun show(source: View, pointerId: Int, keyRect: RectF, label: String, highlight: Boolean) {
        getLocationInWindow(ownLoc)
        source.getLocationInWindow(srcLoc)
        val dx = (srcLoc[0] - ownLoc[0]).toFloat()
        val dy = (srcLoc[1] - ownLoc[1]).toFloat()
        val popW = maxOf(keyRect.width() * 1.32f, 44f * density)
        val popH = (keyRect.height() * 1.15f).coerceIn(40f * density, 62f * density)
        val gap = 6f * density
        val maxLeft = maxOf(2f * density, width - popW - 2f * density)
        val left = (keyRect.centerX() + dx - popW / 2f).coerceIn(2f * density, maxLeft)
        val top = (keyRect.top + dy - gap - popH).coerceAtLeast(0f)
        val bubble = bubbles.getOrPut(Owner(source, pointerId)) { Bubble(RectF(), label, highlight) }
        bubble.rect.set(left, top, left + popW, top + popH)
        bubble.label = label
        bubble.highlight = highlight
        invalidate()
    }

    fun hide(source: View, pointerId: Int) {
        if (bubbles.remove(Owner(source, pointerId)) != null) invalidate()
    }

    /** Hides every preview of [source]. */
    fun hideAll(source: View) {
        if (bubbles.keys.removeAll { it.source === source }) invalidate()
    }

    fun clear() {
        if (bubbles.isNotEmpty()) {
            bubbles.clear()
            invalidate()
        }
    }

    override fun onTouchEvent(event: MotionEvent): Boolean = false

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        val r = 9f * density
        for (b in bubbles.values) {
            paint.color = palette.keyShadow
            shadowRect.set(b.rect.left, b.rect.top + 2f * density, b.rect.right, b.rect.bottom + 2f * density)
            canvas.drawRoundRect(shadowRect, r, r, paint)
            paint.color = if (b.highlight) palette.accentBg else palette.popupBg
            canvas.drawRoundRect(b.rect, r, r, paint)
            textPaint.color = if (b.highlight) palette.accentText else palette.keyText
            textPaint.textSize = minOf(26f * density, b.rect.height() * 0.55f)
            val fm = textPaint.fontMetrics
            canvas.drawText(b.label, b.rect.centerX(), b.rect.centerY() - (fm.ascent + fm.descent) / 2f, textPaint)
        }
    }
}
