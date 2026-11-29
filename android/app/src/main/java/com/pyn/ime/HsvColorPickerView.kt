package com.pyn.ime

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ComposeShader
import android.graphics.LinearGradient
import android.graphics.Paint
import android.graphics.PorterDuff
import android.graphics.RectF
import android.graphics.Shader
import android.view.MotionEvent
import android.view.View

/** Saturation/value plane plus a hue rail; reports every user change through [onColorChanged]. */
class HsvColorPickerView(context: Context) : View(context) {

    var onColorChanged: ((Int) -> Unit)? = null

    private val density = resources.displayMetrics.density
    private val hsv = floatArrayOf(217f, 0.84f, 0.92f)
    private val thumbR = 11f * density
    private val hueH = 14f * density
    private val gap = 20f * density
    private val corner = 12f * density

    private val svRect = RectF()
    private val hueRect = RectF()
    private val svPaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val huePaint = Paint(Paint.ANTI_ALIAS_FLAG)
    private val thumbFill = Paint(Paint.ANTI_ALIAS_FLAG)
    private val thumbRing = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        strokeWidth = 3f * density
        color = Color.WHITE
        setShadowLayer(3f * density, 0f, 1f * density, 0x66000000)
    }
    private var shaderHue = Float.NaN
    private var dragTarget = 0 // 0 none, 1 sat/val, 2 hue

    init {
        // Shadow layers and composed gradients render reliably on a software layer (minSdk 26).
        setLayerType(LAYER_TYPE_SOFTWARE, null)
    }

    val color: Int get() = Color.HSVToColor(hsv)

    fun setColor(c: Int) {
        val keepHue = hsv[0]
        Color.colorToHSV(c, hsv)
        if (hsv[1] == 0f || hsv[2] == 0f) hsv[0] = keepHue // grays have no hue; keep the rail put
        invalidate()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val w = MeasureSpec.getSize(widthMeasureSpec)
        val svH = (w - 2 * thumbR) * 0.62f
        setMeasuredDimension(w, (thumbR + svH + gap + hueH + thumbR).toInt())
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        val svH = (w - 2 * thumbR) * 0.62f
        svRect.set(thumbR, thumbR, w - thumbR, thumbR + svH)
        hueRect.set(thumbR, svRect.bottom + gap, w - thumbR, svRect.bottom + gap + hueH)
        huePaint.shader = LinearGradient(
            hueRect.left, 0f, hueRect.right, 0f,
            intArrayOf(Color.RED, Color.YELLOW, Color.GREEN, Color.CYAN, Color.BLUE, Color.MAGENTA, Color.RED),
            null, Shader.TileMode.CLAMP
        )
        shaderHue = Float.NaN
    }

    override fun onDraw(canvas: Canvas) {
        if (shaderHue != hsv[0]) {
            shaderHue = hsv[0]
            val pure = Color.HSVToColor(floatArrayOf(hsv[0], 1f, 1f))
            val sat = LinearGradient(svRect.left, 0f, svRect.right, 0f, Color.WHITE, pure, Shader.TileMode.CLAMP)
            val value = LinearGradient(0f, svRect.top, 0f, svRect.bottom, Color.TRANSPARENT, Color.BLACK, Shader.TileMode.CLAMP)
            svPaint.shader = ComposeShader(sat, value, PorterDuff.Mode.SRC_OVER)
        }
        canvas.drawRoundRect(svRect, corner, corner, svPaint)
        canvas.drawRoundRect(hueRect, hueH / 2f, hueH / 2f, huePaint)

        val sx = svRect.left + hsv[1] * svRect.width()
        val sy = svRect.top + (1f - hsv[2]) * svRect.height()
        drawThumb(canvas, sx, sy, color)
        val hx = hueRect.left + (hsv[0] / 360f) * hueRect.width()
        drawThumb(canvas, hx, hueRect.centerY(), Color.HSVToColor(floatArrayOf(hsv[0], 1f, 1f)))
    }

    private fun drawThumb(canvas: Canvas, x: Float, y: Float, fill: Int) {
        val r = thumbR - 2f * density
        thumbFill.color = fill
        canvas.drawCircle(x, y, r, thumbFill)
        canvas.drawCircle(x, y, r, thumbRing)
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                dragTarget = if (event.y <= svRect.bottom + gap / 2f) 1 else 2
                parent?.requestDisallowInterceptTouchEvent(true)
                update(event.x, event.y)
            }
            MotionEvent.ACTION_MOVE -> if (dragTarget != 0) update(event.x, event.y)
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                dragTarget = 0
                parent?.requestDisallowInterceptTouchEvent(false)
            }
        }
        return true
    }

    private fun update(x: Float, y: Float) {
        if (dragTarget == 1) {
            hsv[1] = ((x - svRect.left) / svRect.width()).coerceIn(0f, 1f)
            hsv[2] = 1f - ((y - svRect.top) / svRect.height()).coerceIn(0f, 1f)
        } else {
            hsv[0] = ((x - hueRect.left) / hueRect.width()).coerceIn(0f, 1f) * 359.9f
        }
        invalidate()
        onColorChanged?.invoke(color)
    }
}