package com.pyn.ime

import android.content.Context
import android.content.res.Configuration

/** Sizes shared by every keyboard panel, so switching panels never changes the window height. */
object KeyboardMetrics {
    /** Portrait height of the key area at 100 %, in dp. */
    private const val BASE_BODY_DP = 224f
    const val MIN_HEIGHT_PERCENT = 80
    const val MAX_HEIGHT_PERCENT = 130
    /** Landscape keyboards are this much lower, so the app stays visible. */
    private const val LANDSCAPE_FACTOR = 0.7f
    /** In landscape the key area never takes more than this share of the screen height. */
    private const val LANDSCAPE_MAX_SCREEN_SHARE = 0.42f
    private const val MIN_BODY_DP = 120f

    fun isLandscape(context: Context): Boolean =
        context.resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE

    /** Height of the key area (keyboards and panels below the candidate bar), in px. */
    fun bodyHeightPx(context: Context): Int {
        val res = context.resources
        val density = res.displayMetrics.density
        val pct = Prefs(context).keyboardHeightPercent.coerceIn(MIN_HEIGHT_PERCENT, MAX_HEIGHT_PERCENT)
        var dp = BASE_BODY_DP * pct / 100f
        if (isLandscape(context)) {
            dp *= LANDSCAPE_FACTOR
            val screenDp = res.displayMetrics.heightPixels / density
            dp = minOf(dp, screenDp * LANDSCAPE_MAX_SCREEN_SHARE)
        }
        return (dp.coerceAtLeast(MIN_BODY_DP) * density).toInt()
    }

    /** System font scale for candidate text, capped so large fonts cannot break the bar. */
    fun candidateFontScale(context: Context): Float =
        context.resources.configuration.fontScale.coerceIn(0.85f, 1.3f)
}
