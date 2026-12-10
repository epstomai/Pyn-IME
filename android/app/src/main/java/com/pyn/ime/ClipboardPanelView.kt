package com.pyn.ime

import android.content.ClipboardManager
import android.content.Context
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.text.TextUtils
import android.util.Log
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import java.io.File

/**
 * Recently copied text. Android 10+ lets only the focused app or the active keyboard read the
 * clipboard, so it is read only while the keyboard is showing (never in the background).
 * Kept in the app's private storage (excluded from backups); clips the system marks as sensitive
 * (passwords) are skipped.
 */
object ClipboardHistory {
    private const val TAG = "PynClipboard"
    private const val FILE_NAME = "clipboard_history.json"
    private const val MAX_ITEMS = 20
    private const val MAX_CHARS = 5000
    /** `ClipDescription.EXTRA_IS_SENSITIVE` (API 33). */
    private const val EXTRA_IS_SENSITIVE = "android.content.extra.IS_SENSITIVE"

    class Item(val text: String, val time: Long)

    private val items = ArrayList<Item>()
    private var loaded = false
    /** Timestamp of the last clip looked at, so an unchanged clipboard is not read again. */
    private var lastClipTime = 0L

    @Synchronized
    fun items(context: Context): List<Item> {
        ensureLoaded(context)
        return items.toList()
    }

    /**
     * Records the current clip if it is new; call only while the keyboard is shown. With [store]
     * false (private fields) the clip is only marked as seen, so it is not recorded later either.
     */
    @Synchronized
    fun capture(context: Context, cm: ClipboardManager, store: Boolean = true) {
        ensureLoaded(context)
        val desc = try {
            cm.primaryClipDescription
        } catch (e: RuntimeException) {
            null
        } ?: return
        val stamp = desc.timestamp
        if (stamp != 0L && stamp == lastClipTime) return
        lastClipTime = stamp
        if (!store) return
        if (desc.extras?.getBoolean(EXTRA_IS_SENSITIVE, false) == true) return
        val clip = try {
            cm.primaryClip
        } catch (e: RuntimeException) {
            null
        } ?: return
        if (clip.itemCount == 0) return
        val text = clip.getItemAt(0).coerceToText(context)?.toString()?.trim().orEmpty()
        if (text.isEmpty()) return
        add(context, text.take(MAX_CHARS))
    }

    @Synchronized
    fun remove(context: Context, text: String) {
        ensureLoaded(context)
        if (items.removeAll { it.text == text }) save(context)
    }

    @Synchronized
    fun clear(context: Context) {
        ensureLoaded(context)
        items.clear()
        save(context)
    }

    private fun add(context: Context, text: String) {
        items.removeAll { it.text == text }
        items.add(0, Item(text, System.currentTimeMillis()))
        while (items.size > MAX_ITEMS) items.removeAt(items.size - 1)
        save(context)
    }

    private fun file(context: Context) = File(context.applicationContext.filesDir, FILE_NAME)

    private fun ensureLoaded(context: Context) {
        if (loaded) return
        loaded = true
        val f = file(context)
        if (!f.isFile) return
        try {
            val arr = JSONArray(f.readText())
            for (i in 0 until arr.length()) {
                val o = arr.optJSONObject(i) ?: continue
                val text = o.optString("text", "")
                if (text.isNotEmpty()) items += Item(text, o.optLong("time", 0L))
            }
        } catch (e: JSONException) {
            Log.w(TAG, "clipboard history unreadable, starting empty", e)
        } catch (e: java.io.IOException) {
            Log.w(TAG, "clipboard history unreadable, starting empty", e)
        }
    }

    private fun save(context: Context) {
        val arr = JSONArray()
        for (it in items) arr.put(JSONObject().put("text", it.text).put("time", it.time))
        try {
            val f = file(context)
            val tmp = File(f.parentFile, "$FILE_NAME.tmp")
            tmp.writeText(arr.toString())
            if (!tmp.renameTo(f)) {
                f.delete()
                tmp.renameTo(f)
            }
        } catch (e: java.io.IOException) {
            Log.w(TAG, "failed to save clipboard history", e)
        }
    }

    /** Whether the system can tell us a clip is sensitive (passwords are then never stored). */
    val canDetectSensitive: Boolean get() = Build.VERSION.SDK_INT >= 33
}

/** Clipboard panel: tap an entry to paste it, long-press to remove it, or clear all. */
class ClipboardPanelView(context: Context) : LinearLayout(context) {

    interface Listener {
        fun onPaste(text: String)
        fun onClose()
    }

    var listener: Listener? = null
    var feedback: KeyFeedback? = null

    private val prefs = Prefs(context)
    private val density = resources.displayMetrics.density
    private var palette = KeyboardTheme.current(context)
    private val title = TextView(context)
    private val clearBtn = TextView(context)
    private val closeBtn = TextView(context)
    private val list = LinearLayout(context).apply { orientation = VERTICAL }
    private val scroll = ScrollView(context)
    private val emptyLabel = TextView(context)

    init {
        orientation = VERTICAL
        val header = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(12), dp(4), dp(6), dp(4))
        }
        title.apply {
            text = "剪贴板 · 点按粘贴，长按删除"
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 13.5f)
        }
        clearBtn.apply {
            text = "清空"
            gravity = Gravity.CENTER
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14f)
            setPadding(dp(12), dp(6), dp(12), dp(6))
            setOnClickListener {
                ClipboardHistory.clear(context)
                refresh()
            }
        }
        closeBtn.apply {
            text = "返回"
            gravity = Gravity.CENTER
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14f)
            setPadding(dp(12), dp(6), dp(12), dp(6))
            setOnClickListener { listener?.onClose() }
        }
        header.addView(title, LayoutParams(0, LayoutParams.WRAP_CONTENT, 1f))
        header.addView(clearBtn, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT).apply { marginEnd = dp(6) })
        header.addView(closeBtn, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT))
        addView(header, LayoutParams(LayoutParams.MATCH_PARENT, dp(44)))

        scroll.addView(list, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
        val middle = android.widget.FrameLayout(context)
        middle.addView(scroll, android.widget.FrameLayout.LayoutParams(
            android.widget.FrameLayout.LayoutParams.MATCH_PARENT,
            android.widget.FrameLayout.LayoutParams.MATCH_PARENT
        ))
        emptyLabel.apply {
            gravity = Gravity.CENTER
            setTextSize(TypedValue.COMPLEX_UNIT_DIP, 14f)
            setPadding(dp(24), 0, dp(24), 0)
        }
        middle.addView(emptyLabel, android.widget.FrameLayout.LayoutParams(
            android.widget.FrameLayout.LayoutParams.MATCH_PARENT,
            android.widget.FrameLayout.LayoutParams.MATCH_PARENT
        ))
        addView(middle, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))
        applyTheme()
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val h = KeyboardMetrics.bodyHeightPx(context)
        super.onMeasure(widthMeasureSpec, MeasureSpec.makeMeasureSpec(h, MeasureSpec.EXACTLY))
    }

    fun refreshTheme() {
        palette = KeyboardTheme.current(context)
        applyTheme()
        refresh()
    }

    private fun applyTheme() {
        setBackgroundColor(palette.bg)
        title.setTextColor(palette.subText)
        clearBtn.setTextColor(palette.keyText)
        closeBtn.setTextColor(palette.keyText)
        clearBtn.background = roundRect(palette.funcKeyBg)
        closeBtn.background = roundRect(palette.funcKeyBg)
        emptyLabel.setTextColor(palette.subText)
    }

    /** Rebuilds the list from [ClipboardHistory]. */
    fun refresh() {
        list.removeAllViews()
        val enabled = prefs.clipboardHistoryEnabled
        val items = if (enabled) ClipboardHistory.items(context) else emptyList()
        clearBtn.visibility = if (items.isEmpty()) GONE else VISIBLE
        emptyLabel.text = if (enabled) {
            "复制的文字会显示在这里"
        } else {
            "剪贴板记录没开，点这里开启\n只存在手机上，最多 20 条；密码框里复制的不会记"
        }
        // Off by default (clips often hold passwords and codes): one tap here opts in, and the
        // service's preference listener starts capturing right away.
        emptyLabel.setOnClickListener(if (enabled) null else View.OnClickListener {
            prefs.clipboardHistoryEnabled = true
            refresh()
        })
        emptyLabel.isClickable = !enabled
        emptyLabel.visibility = if (items.isEmpty()) VISIBLE else GONE
        for (item in items) {
            val row = TextView(context).apply {
                text = item.text
                maxLines = 2
                ellipsize = TextUtils.TruncateAt.END
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 15f)
                setTextColor(palette.keyText)
                setPadding(dp(12), dp(10), dp(12), dp(10))
                background = roundRect(palette.keyBg)
                setOnClickListener {
                    feedback?.keyDown(it)
                    listener?.onPaste(item.text)
                }
                setOnLongClickListener {
                    ClipboardHistory.remove(context, item.text)
                    refresh()
                    true
                }
            }
            list.addView(row, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT).apply {
                setMargins(dp(6), dp(3), dp(6), dp(3))
            })
        }
        scroll.scrollTo(0, 0)
    }

    override fun onVisibilityChanged(changedView: View, visibility: Int) {
        super.onVisibilityChanged(changedView, visibility)
        if (visibility == VISIBLE && changedView === this) refresh()
    }

    private fun roundRect(color: Int) = GradientDrawable().apply {
        setColor(color)
        cornerRadius = 6.5f * density
    }

    private fun dp(v: Int): Int = (v * density).toInt()
}
