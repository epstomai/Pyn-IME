package com.pyn.ime

import android.content.Context
import android.content.res.Configuration
import android.graphics.Color

data class KeyboardPalette(
    val isDark: Boolean,
    val bg: Int,
    val barBg: Int,
    val keyBg: Int,
    val keyPressedBg: Int,
    val funcKeyBg: Int,
    val funcKeyPressedBg: Int,
    val accentBg: Int,
    val accentPressedBg: Int,
    val keyShadow: Int,
    val keyText: Int,
    val subText: Int,
    val accentText: Int,
    /** Accent used as a text color on [barBg] / [keyBg] (first candidate); contrast-adjusted. */
    val accentOnBar: Int,
    val divider: Int,
    val chipBg: Int,
    val chipActiveBg: Int,
    val popupBg: Int
)

object KeyboardTheme {
    /** Accent swatches offered in settings. A color of 0 means "built-in default blue". */
    val PRESETS: List<Pair<String, Int>> = listOf(
        "默认" to 0,
        "靛" to 0xFF4F46E5.toInt(),
        "紫" to 0xFF9333EA.toInt(),
        "粉" to 0xFFDB2777.toInt(),
        "红" to 0xFFDC2626.toInt(),
        "橙" to 0xFFEA580C.toInt(),
        "绿" to 0xFF16A34A.toInt(),
        "青" to 0xFF0D9488.toInt()
    )

    fun isNight(context: Context): Boolean =
        (context.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) ==
            Configuration.UI_MODE_NIGHT_YES

    fun current(context: Context): KeyboardPalette {
        val base = if (isNight(context)) DARK else LIGHT
        val accent = Prefs(context).accentColor
        return if (accent == 0) base else withAccent(base, accent or 0xFF000000.toInt())
    }

    /** Accent the keyboard uses when no custom color is set (depends on day/night). */
    fun defaultAccent(context: Context): Int = (if (isNight(context)) DARK else LIGHT).accentBg

    fun withAccent(base: KeyboardPalette, accent: Int): KeyboardPalette = base.copy(
        accentBg = accent,
        accentPressedBg = blend(accent, Color.BLACK, if (base.isDark) 0.22f else 0.15f),
        accentText = readableOn(accent),
        accentOnBar = ensureContrast(accent, base.barBg, 3f),
        chipActiveBg = if (base.isDark) blend(base.barBg, accent, 0.55f)
        else blend(Color.WHITE, accent, 0.18f)
    )

    /** Accepts `#RGB` / `#RRGGBB` (the `#` is optional); returns an opaque ARGB int. */
    fun parseHex(raw: String): Int? {
        val hex = raw.trim().removePrefix("#")
        if (hex.isEmpty() || !hex.all { it.isDigit() || it.lowercaseChar() in 'a'..'f' }) return null
        val full = when (hex.length) {
            3 -> hex.map { "$it$it" }.joinToString("")
            6 -> hex
            else -> return null
        }
        return 0xFF000000.toInt() or full.toInt(16)
    }

    fun formatHex(color: Int): String = String.format("#%06X", color and 0xFFFFFF)

    fun blend(a: Int, b: Int, t: Float): Int {
        val k = t.coerceIn(0f, 1f)
        fun ch(x: Int, y: Int) = Math.round(x + (y - x) * k)
        return Color.rgb(
            ch(Color.red(a), Color.red(b)),
            ch(Color.green(a), Color.green(b)),
            ch(Color.blue(a), Color.blue(b))
        )
    }

    private fun luminance(c: Int): Double {
        fun lin(v: Int): Double {
            val s = v / 255.0
            return if (s <= 0.04045) s / 12.92 else Math.pow((s + 0.055) / 1.055, 2.4)
        }
        return 0.2126 * lin(Color.red(c)) + 0.7152 * lin(Color.green(c)) + 0.0722 * lin(Color.blue(c))
    }

    fun contrast(a: Int, b: Int): Double {
        val la = luminance(a)
        val lb = luminance(b)
        return (maxOf(la, lb) + 0.05) / (minOf(la, lb) + 0.05)
    }

    fun readableOn(bg: Int): Int {
        val dark = Color.parseColor("#0A0A0A")
        return if (contrast(Color.WHITE, bg) >= contrast(dark, bg)) Color.WHITE else dark
    }

    /** Moves [fg] toward black/white until it reaches [ratio] against [bg]. */
    fun ensureContrast(fg: Int, bg: Int, ratio: Float): Int {
        if (contrast(fg, bg) >= ratio) return fg
        val target = if (contrast(Color.BLACK, bg) >= contrast(Color.WHITE, bg)) Color.BLACK else Color.WHITE
        for (step in 1..20) {
            val c = blend(fg, target, step / 20f)
            if (contrast(c, bg) >= ratio) return c
        }
        return target
    }

    private val DARK = KeyboardPalette(
        isDark = true,
        bg = Color.parseColor("#181A1F"),
        barBg = Color.parseColor("#1F2228"),
        keyBg = Color.parseColor("#2E323B"),
        keyPressedBg = Color.parseColor("#444B58"),
        funcKeyBg = Color.parseColor("#242830"),
        funcKeyPressedBg = Color.parseColor("#39404D"),
        accentBg = Color.parseColor("#3B82F6"),
        accentPressedBg = Color.parseColor("#2563EB"),
        keyShadow = Color.parseColor("#0D0F12"),
        keyText = Color.parseColor("#F3F4F6"),
        subText = Color.parseColor("#9CA3AF"),
        accentText = Color.WHITE,
        accentOnBar = Color.parseColor("#3B82F6"),
        divider = Color.parseColor("#2D323C"),
        chipBg = Color.parseColor("#2A2F38"),
        chipActiveBg = Color.parseColor("#1D4ED8"),
        popupBg = Color.parseColor("#3F4654")
    )

    private val LIGHT = KeyboardPalette(
        isDark = false,
        bg = Color.parseColor("#E5E7EC"),
        barBg = Color.parseColor("#F1F3F6"),
        keyBg = Color.parseColor("#FFFFFF"),
        keyPressedBg = Color.parseColor("#D5DCE8"),
        funcKeyBg = Color.parseColor("#CFD4DF"),
        funcKeyPressedBg = Color.parseColor("#BAC2D1"),
        accentBg = Color.parseColor("#2563EB"),
        accentPressedBg = Color.parseColor("#1D4ED8"),
        keyShadow = Color.parseColor("#B5BCC9"),
        keyText = Color.parseColor("#111827"),
        subText = Color.parseColor("#6B7280"),
        accentText = Color.WHITE,
        accentOnBar = Color.parseColor("#2563EB"),
        divider = Color.parseColor("#D1D5DB"),
        chipBg = Color.parseColor("#E2E6EE"),
        chipActiveBg = Color.parseColor("#DBEAFE"),
        popupBg = Color.parseColor("#FFFFFF")
    )
}