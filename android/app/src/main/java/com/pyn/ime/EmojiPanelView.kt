package com.pyn.ime

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Paint
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Handler
import android.os.Looper
import android.util.TypedValue
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.widget.AbsListView
import android.widget.BaseAdapter
import android.widget.GridView
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView
import java.util.concurrent.Executors

/**
 * Emoji lists generated from Unicode ranges and filtered to what the system emoji font can draw
 * (no bundled emoji data). Built once per process, off the UI thread.
 */
object EmojiData {
    class Category(val name: String, val icon: String, val emojis: List<String>)

    @Volatile
    private var cached: List<Category>? = null
    private val loader = Executors.newSingleThreadExecutor { r ->
        Thread(r, "pyn-emoji").apply { isDaemon = true }
    }
    private val mainHandler = Handler(Looper.getMainLooper())

    /** Calls [onReady] on the main thread with the categories (immediately when cached). */
    fun load(onReady: (List<Category>) -> Unit) {
        cached?.let {
            onReady(it)
            return
        }
        loader.execute {
            val built = cached ?: build().also { cached = it }
            mainHandler.post { onReady(built) }
        }
    }

    private fun build(): List<Category> {
        val paint = Paint()
        val seen = HashSet<String>()
        fun emoji(cp: Int): String {
            val base = String(Character.toChars(cp))
            // Symbols that default to text style get VS16 to ask for the colour emoji glyph.
            return if (cp < 0x1F000) base + "️" else base
        }
        fun collect(points: List<Int>): List<String> = points
            .map { emoji(it) }
            .filter { paint.hasGlyph(it) && seen.add(it) }
        fun ranges(vararg r: IntRange): List<Int> = r.flatMap { it.toList() }

        val people = collect(
            ranges(
                0x1F600..0x1F64F, 0x1F910..0x1F92F, 0x1F970..0x1F97A, 0x1F9D0..0x1F9DF,
                0x1FAE0..0x1FAE8, 0x1F440..0x1F450, 0x1F466..0x1F487, 0x1F930..0x1F939,
                0x1FAF0..0x1FAF8
            ) + listOf(0x1F4AA, 0x1F590, 0x1F595, 0x1F596, 0x261D, 0x270A, 0x270B, 0x270C, 0x270D)
        )
        val nature = collect(
            ranges(
                0x1F400..0x1F43F, 0x1F980..0x1F9AE, 0x1F330..0x1F344, 0x1F300..0x1F320,
                0x1FAB0..0x1FABD
            ) + listOf(0x1F490, 0x2600, 0x2601, 0x2602, 0x2603, 0x2604, 0x26A1, 0x2744, 0x2B50, 0x1F525, 0x1F4A7)
        )
        val food = collect(
            ranges(0x1F345..0x1F37F, 0x1F950..0x1F96F, 0x1F9C0..0x1F9CB, 0x1FAD0..0x1FADB) + listOf(0x2615)
        )
        val activity = collect(
            ranges(
                0x1F380..0x1F393, 0x1F3A0..0x1F3D3, 0x1F93C..0x1F94F, 0x1FA80..0x1FA8F, 0x1F3F8..0x1F3FA
            ) + listOf(0x26BD, 0x26BE, 0x26F3, 0x26F8)
        )
        val travel = collect(
            ranges(0x1F680..0x1F6FF, 0x1F3D4..0x1F3F0, 0x1F5FA..0x1F5FF, 0x26F0..0x26FA) + listOf(0x2708)
        )
        val objects = collect(
            ranges(
                0x1F4A0..0x1F4FF, 0x1F500..0x1F53D, 0x1F550..0x1F567, 0x1F56F..0x1F5F9,
                0x1F9E0..0x1F9FF, 0x1FA70..0x1FA7C, 0x1FA90..0x1FAAF, 0x23F0..0x23F3
            ) + listOf(0x231A, 0x231B, 0x2328, 0x260E, 0x2702, 0x270F, 0x2712)
        )
        val symbols = collect(
            listOf(0x2764, 0x1F9E1, 0x1F90D, 0x1F90E, 0x1F5A4, 0x1FA75, 0x1FA76, 0x1FA77) +
                ranges(0x1F493..0x1F49F, 0x2648..0x2653, 0x1F191..0x1F19A, 0x1F232..0x1F23A, 0x1F7E0..0x1F7EB) +
                listOf(
                    0x2614, 0x2618, 0x2620, 0x2622, 0x2623, 0x2626, 0x262A, 0x262E, 0x262F, 0x2638,
                    0x2639, 0x263A, 0x2640, 0x2642, 0x265F, 0x2660, 0x2663, 0x2665, 0x2666, 0x2668,
                    0x267B, 0x267E, 0x267F, 0x2692, 0x2693, 0x2694, 0x2695, 0x2696, 0x2697, 0x2699,
                    0x269B, 0x269C, 0x26A0, 0x26A7, 0x26AA, 0x26AB, 0x26B0, 0x26B1, 0x26C4, 0x26C5,
                    0x26C8, 0x26CE, 0x26CF, 0x26D1, 0x26D3, 0x26D4, 0x26E9, 0x26EA, 0x26FD, 0x2705,
                    0x2714, 0x2716, 0x271D, 0x2721, 0x2728, 0x2733, 0x2734, 0x2747, 0x274C, 0x274E,
                    0x2753, 0x2754, 0x2755, 0x2757, 0x2763, 0x2795, 0x2796, 0x2797, 0x27A1, 0x27B0,
                    0x27BF, 0x2B05, 0x2B06, 0x2B07, 0x2B1B, 0x2B1C, 0x2B55, 0x3030, 0x303D, 0x3297,
                    0x3299, 0x203C, 0x2049, 0x2122, 0x2139, 0x2194, 0x2195, 0x2196, 0x2197, 0x2198,
                    0x2199, 0x21A9, 0x21AA, 0x24C2, 0x25AA, 0x25AB, 0x25B6, 0x25C0, 0x25FB, 0x25FC,
                    0x25FD, 0x25FE, 0x1F170, 0x1F171, 0x1F17E, 0x1F17F, 0x1F18E, 0x1F201, 0x1F202,
                    0x1F21A, 0x1F22F, 0x1F250, 0x1F251
                )
        )
        // Flags: every regional-indicator pair the font draws as one flag.
        val flags = ArrayList<String>()
        for (s in listOf(0x1F3C1, 0x1F6A9, 0x1F38C, 0x1F3F4, 0x1F3F3).map { emoji(it) }) {
            if (paint.hasGlyph(s) && seen.add(s)) flags += s
        }
        for (a in 0 until 26) {
            for (b in 0 until 26) {
                val s = String(Character.toChars(0x1F1E6 + a)) + String(Character.toChars(0x1F1E6 + b))
                if (paint.hasGlyph(s)) flags += s
            }
        }
        return listOf(
            Category("笑脸", "😀", people),
            Category("自然", "🐱", nature),
            Category("食物", "🍔", food),
            Category("活动", "⚽", activity),
            Category("出行", "🚗", travel),
            Category("物品", "💡", objects),
            Category("符号", "❤️", symbols),
            Category("旗帜", "🏁", flags)
        ).filter { it.emojis.isNotEmpty() }
    }
}

/** Emoji panel: category tabs (recently used first), a scrolling grid, and ABC / space / delete. */
class EmojiPanelView(context: Context) : LinearLayout(context) {

    interface Listener {
        fun onEmoji(text: String)
        fun onSpace()
        fun onBackspace(repeat: Boolean, byWord: Boolean)
        fun onBackspaceRelease()
        fun onClose()
    }

    var listener: Listener? = null
    var feedback: KeyFeedback? = null
    var longPressDelayMs: Long = 300L

    private val prefs = Prefs(context)
    private val density = resources.displayMetrics.density
    private var palette = KeyboardTheme.current(context)
    private var categories: List<EmojiData.Category> = emptyList()
    private var shown: List<String> = emptyList()
    private var selected = 0

    private val tabRow = LinearLayout(context).apply {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
    }
    private val tabScroll = HorizontalScrollView(context).apply {
        isHorizontalScrollBarEnabled = false
        addView(tabRow)
    }
    private val grid = GridView(context)
    private val emptyLabel = TextView(context)
    private val adapter = EmojiAdapter()
    private val bottomRow = LinearLayout(context).apply {
        orientation = HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
    }
    private val abcKey = keyButton("ABC", "返回键盘")
    private val spaceKey = keyButton("空格", "空格")
    private val deleteKey = keyButton("⌫", "删除")
    private val repeater = KeyRepeater { byWord -> listener?.onBackspace(repeat = true, byWord = byWord) }

    init {
        orientation = VERTICAL
        addView(tabScroll, LayoutParams(LayoutParams.MATCH_PARENT, dp(40)))
        grid.apply {
            numColumns = GridView.AUTO_FIT
            columnWidth = dp(46)
            stretchMode = GridView.STRETCH_COLUMN_WIDTH
            verticalSpacing = dp(2)
            horizontalSpacing = 0
            isVerticalScrollBarEnabled = false
            selector = GradientDrawable()
            adapter = this@EmojiPanelView.adapter
            setOnItemClickListener { _, view, position, _ ->
                val e = shown.getOrNull(position) ?: return@setOnItemClickListener
                feedback?.keyDown(view)
                pick(e)
            }
        }
        val middle = android.widget.FrameLayout(context).apply {
            addView(grid, android.widget.FrameLayout.LayoutParams(
                android.widget.FrameLayout.LayoutParams.MATCH_PARENT,
                android.widget.FrameLayout.LayoutParams.MATCH_PARENT
            ))
            addView(emptyLabel, android.widget.FrameLayout.LayoutParams(
                android.widget.FrameLayout.LayoutParams.MATCH_PARENT,
                android.widget.FrameLayout.LayoutParams.MATCH_PARENT
            ))
        }
        emptyLabel.apply {
            gravity = Gravity.CENTER
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
            text = "正在加载表情…"
        }
        addView(middle, LayoutParams(LayoutParams.MATCH_PARENT, 0, 1f))

        bottomRow.setPadding(dp(4), dp(4), dp(4), dp(6))
        bottomRow.addView(abcKey, LayoutParams(0, LayoutParams.MATCH_PARENT, 1.4f).apply { marginEnd = dp(5) })
        bottomRow.addView(spaceKey, LayoutParams(0, LayoutParams.MATCH_PARENT, 4f).apply { marginEnd = dp(5) })
        bottomRow.addView(deleteKey, LayoutParams(0, LayoutParams.MATCH_PARENT, 1.4f))
        addView(bottomRow, LayoutParams(LayoutParams.MATCH_PARENT, dp(50)))

        abcKey.setOnClickListener {
            feedback?.keyDown(it)
            listener?.onClose()
        }
        spaceKey.setOnClickListener {
            feedback?.keyDown(it, KeyFeedback.Sound.SPACE)
            listener?.onSpace()
        }
        setupDeleteKey()
        applyTheme()
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun setupDeleteKey() {
        deleteKey.setOnTouchListener { v, event ->
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    v.isPressed = true
                    feedback?.keyDown(v, KeyFeedback.Sound.DELETE)
                    listener?.onBackspace(repeat = false, byWord = false)
                    repeater.initialDelayMs = longPressDelayMs + 100L
                    repeater.start()
                }
                MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                    v.isPressed = false
                    repeater.stop()
                    listener?.onBackspaceRelease()
                }
            }
            true
        }
        // TalkBack double-tap.
        deleteKey.setOnClickListener {
            listener?.onBackspace(repeat = false, byWord = false)
            listener?.onBackspaceRelease()
        }
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val h = KeyboardMetrics.bodyHeightPx(context)
        super.onMeasure(widthMeasureSpec, MeasureSpec.makeMeasureSpec(h, MeasureSpec.EXACTLY))
    }

    override fun onVisibilityChanged(changedView: View, visibility: Int) {
        super.onVisibilityChanged(changedView, visibility)
        if (visibility != VISIBLE) repeater.stop()
    }

    /** Called each time the panel opens: recently used first when there are any. */
    fun open() {
        EmojiData.load { cats ->
            categories = cats
            val recents = prefs.recentEmojis
            selected = if (recents.isNotEmpty()) 0 else 1
            rebuildTabs()
            showCategory(selected)
        }
    }

    fun refreshTheme() {
        palette = KeyboardTheme.current(context)
        applyTheme()
        rebuildTabs()
        adapter.notifyDataSetChanged()
    }

    private fun applyTheme() {
        setBackgroundColor(palette.bg)
        emptyLabel.setTextColor(palette.subText)
        for (key in listOf(abcKey, spaceKey, deleteKey)) {
            key.setTextColor(palette.keyText)
            key.background = keyBackground(if (key === spaceKey) palette.keyBg else palette.funcKeyBg)
        }
    }

    private fun tabLabels(): List<Pair<String, String>> =
        listOf("🕘" to "最近使用") + categories.map { it.icon to it.name }

    private fun rebuildTabs() {
        tabRow.removeAllViews()
        tabLabels().forEachIndexed { i, (icon, name) ->
            val tab = TextView(context).apply {
                text = icon
                gravity = Gravity.CENTER
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 20f)
                contentDescription = name
                background = if (i == selected) roundRect(palette.chipActiveBg) else null
                setOnClickListener {
                    selected = i
                    rebuildTabs()
                    showCategory(i)
                }
            }
            tabRow.addView(tab, LayoutParams(dp(46), dp(36)).apply { marginStart = dp(2) })
        }
    }

    private fun showCategory(index: Int) {
        shown = if (index == 0) prefs.recentEmojis else categories.getOrNull(index - 1)?.emojis.orEmpty()
        emptyLabel.text = if (index == 0) "最近使用的表情会显示在这里" else "没有可显示的表情"
        emptyLabel.visibility = if (shown.isEmpty()) VISIBLE else GONE
        adapter.notifyDataSetChanged()
        grid.setSelection(0)
    }

    private fun pick(emoji: String) {
        listener?.onEmoji(emoji)
        val recents = prefs.recentEmojis.toMutableList()
        recents.remove(emoji)
        recents.add(0, emoji)
        prefs.recentEmojis = recents.take(MAX_RECENTS)
    }

    private inner class EmojiAdapter : BaseAdapter() {
        override fun getCount(): Int = shown.size
        override fun getItem(position: Int): Any = shown[position]
        override fun getItemId(position: Int): Long = position.toLong()

        override fun getView(position: Int, convertView: View?, parent: ViewGroup?): View {
            val tv = (convertView as? TextView) ?: TextView(context).apply {
                gravity = Gravity.CENTER
                setTextSize(TypedValue.COMPLEX_UNIT_DIP, 26f)
                typeface = Typeface.DEFAULT
                layoutParams = AbsListView.LayoutParams(AbsListView.LayoutParams.MATCH_PARENT, dp(48))
            }
            tv.text = shown.getOrNull(position).orEmpty()
            tv.setTextColor(palette.keyText)
            return tv
        }
    }

    private fun keyButton(label: String, description: String): TextView = TextView(context).apply {
        text = label
        gravity = Gravity.CENTER
        setTextSize(TypedValue.COMPLEX_UNIT_DIP, 15f)
        contentDescription = description
        isClickable = true
    }

    private fun keyBackground(color: Int) = android.graphics.drawable.StateListDrawable().apply {
        addState(intArrayOf(android.R.attr.state_pressed), roundRect(palette.keyPressedBg))
        addState(intArrayOf(), roundRect(color))
    }

    private fun roundRect(color: Int) = GradientDrawable().apply {
        setColor(color)
        cornerRadius = 6.5f * density
    }

    private fun dp(v: Int): Int = (v * density).toInt()

    companion object {
        private const val MAX_RECENTS = 32
    }
}
