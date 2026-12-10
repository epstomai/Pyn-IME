package com.pyn.ime

import android.app.Activity
import android.app.AlertDialog
import android.content.ComponentName
import android.content.res.ColorStateList
import android.content.Intent
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.text.Editable
import android.text.InputFilter
import android.text.TextWatcher
import android.text.format.Formatter
import android.provider.Settings
import android.util.TypedValue
import android.view.Gravity
import android.view.inputmethod.InputMethodManager
import android.view.View
import android.widget.Button
import android.widget.EditText
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.Switch
import android.widget.TextView

class SettingsActivity : Activity() {

    private lateinit var prefs: Prefs
    private lateinit var enabledTv: TextView
    private lateinit var enableBtn: Button
    private lateinit var currentTv: TextView
    private lateinit var switchBtn: Button
    private lateinit var statusTv: TextView
    private lateinit var retryBtn: Button
    private lateinit var statsTv: TextView
    private lateinit var warningTv: TextView

    private val modelListener: (ModelManager.State) -> Unit = { st ->
        renderStatus(st)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        title = "Pyn 拼音 (26键)"
        prefs = Prefs(this)

        val d = resources.displayMetrics.density
        fun dp(v: Int) = (v * d).toInt()
        val palette = KeyboardTheme.current(this)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(16), dp(16), dp(24))
        }

        fun section(title: String) {
            root.addView(TextView(this).apply {
                text = title
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
                typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
                setTextColor(palette.subText)
                setPadding(dp(4), dp(20), dp(4), dp(4))
            })
        }

        // Status: is the keyboard enabled and selected, and is the model ready.
        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(14), dp(6), dp(14), dp(12))
            background = GradientDrawable().apply {
                setColor(palette.barBg)
                cornerRadius = dp(10).toFloat()
            }
        }
        fun statusRow(button: Button): TextView {
            val tv = TextView(this).apply {
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                setTextColor(palette.keyText)
            }
            card.addView(LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                minimumHeight = dp(44)
                addView(tv, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
                addView(button)
            })
            return tv
        }
        enableBtn = Button(this).apply {
            text = "去启用"
            setOnClickListener { startActivity(Intent(Settings.ACTION_INPUT_METHOD_SETTINGS)) }
        }
        switchBtn = Button(this).apply {
            text = "切换"
            setOnClickListener { imm().showInputMethodPicker() }
        }
        retryBtn = Button(this).apply {
            text = "重试"
            setOnClickListener { ModelManager.ensureInitialized(this@SettingsActivity) }
        }
        enabledTv = statusRow(enableBtn)
        currentTv = statusRow(switchBtn)
        statusTv = statusRow(retryBtn)
        statsTv = TextView(this).apply {
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 12.5f)
            setTextColor(palette.subText)
        }
        warningTv = TextView(this).apply {
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 12.5f)
            setTextColor(if (palette.isDark) 0xFFFFB4AB.toInt() else 0xFFB3261E.toInt())
            setPadding(0, dp(4), 0, 0)
            visibility = View.GONE
        }
        card.addView(statsTv)
        card.addView(warningTv)
        root.addView(card, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT,
            LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { bottomMargin = dp(14) })

        // Test input box
        val testLabel = TextView(this).apply {
            text = "打字测试区"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
            setTextColor(palette.subText)
        }
        val testInput = EditText(this).apply {
            hint = "点击这里弹出 Pyn 拼音测试输入…"
            minLines = 3
            gravity = Gravity.TOP or Gravity.START
        }
        root.addView(testLabel)
        root.addView(testInput, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { bottomMargin = dp(16) })

        section("外观")
        // Keyboard accent color: presets + custom #RRGGBB
        val accentLabel = TextView(this).apply {
            text = "键盘主题色"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
            setTextColor(palette.keyText)
            setPadding(dp(4), dp(6), dp(4), 0)
        }
        root.addView(accentLabel, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { bottomMargin = dp(8) })

        val swatchRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(2), dp(2), dp(2), dp(2))
        }
        val swatches = ArrayList<TextView>()
        val previewDot = View(this)
        val customLabel = TextView(this).apply {
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
            setTextColor(palette.keyText)
        }
        val switches = ArrayList<Switch>()
        val seekBars = ArrayList<SeekBar>()

        fun tintSwitches() {
            val cur = prefs.accentColor
            val accent = if (cur == 0) KeyboardTheme.defaultAccent(this) else cur
            val states = arrayOf(intArrayOf(android.R.attr.state_checked), intArrayOf())
            switches.forEach { sw ->
                sw.thumbTintList = ColorStateList(states, intArrayOf(accent, palette.keyPressedBg))
                sw.trackTintList = ColorStateList(states, intArrayOf(
                    KeyboardTheme.blend(palette.barBg, accent, 0.55f), palette.chipBg
                ))
            }
            val accentTint = ColorStateList.valueOf(accent)
            seekBars.forEach { bar ->
                bar.thumbTintList = accentTint
                bar.progressTintList = accentTint
            }
        }

        fun renderAccent() {
            val cur = prefs.accentColor
            val effective = if (cur == 0) KeyboardTheme.defaultAccent(this) else cur
            KeyboardTheme.PRESETS.forEachIndexed { i, (_, color) ->
                val shown = if (color == 0) KeyboardTheme.defaultAccent(this) else color
                val selected = cur == color
                swatches[i].background = GradientDrawable().apply {
                    shape = GradientDrawable.OVAL
                    setColor(shown)
                    if (selected) setStroke(dp(3), palette.keyText)
                }
                swatches[i].text = if (selected) "✓" else ""
                swatches[i].setTextColor(KeyboardTheme.readableOn(shown))
            }
            previewDot.background = GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setColor(effective)
            }
            val isCustom = cur != 0 && KeyboardTheme.PRESETS.none { it.second == cur }
            customLabel.text = if (isCustom) "自定义 · ${KeyboardTheme.formatHex(cur)}"
            else "当前 · ${KeyboardTheme.formatHex(effective)}"
            tintSwitches()
        }

        fun openColorPicker() {
            val cur = prefs.accentColor
            val start = if (cur == 0) KeyboardTheme.defaultAccent(this) else cur
            val picker = HsvColorPickerView(this).apply { setColor(start) }
            val swatch = View(this)
            fun paintSwatch(c: Int) {
                swatch.background = GradientDrawable().apply {
                    setColor(c)
                    cornerRadius = dp(8).toFloat()
                }
            }
            paintSwatch(start)
            val hexEdit = EditText(this).apply {
                setText(KeyboardTheme.formatHex(start))
                isSingleLine = true
                typeface = Typeface.MONOSPACE
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
                filters = arrayOf(InputFilter.LengthFilter(7))
            }
            var syncing = false
            picker.onColorChanged = { c ->
                paintSwatch(c)
                syncing = true
                hexEdit.setText(KeyboardTheme.formatHex(c))
                syncing = false
            }
            hexEdit.addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}
                override fun afterTextChanged(s: Editable?) {
                    if (syncing) return
                    val raw = s?.toString()?.trim()?.removePrefix("#") ?: return
                    if (raw.length != 6) return
                    KeyboardTheme.parseHex(raw)?.let {
                        picker.setColor(it)
                        paintSwatch(it)
                    }
                }
            })
            val content = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(dp(20), dp(12), dp(20), 0)
                addView(picker, LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
                ))
                addView(LinearLayout(this@SettingsActivity).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    setPadding(0, dp(14), 0, 0)
                    addView(swatch, LinearLayout.LayoutParams(dp(40), dp(40)).apply { marginEnd = dp(12) })
                    addView(hexEdit, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
                })
            }
            AlertDialog.Builder(this)
                .setTitle("自定义主题色")
                .setView(content)
                .setNegativeButton("取消", null)
                .setPositiveButton("确定") { _, _ ->
                    prefs.accentColor = picker.color or 0xFF000000.toInt()
                    renderAccent()
                }
                .show()
        }

        KeyboardTheme.PRESETS.forEach { (name, color) ->
            val sw = TextView(this).apply {
                gravity = Gravity.CENTER
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                typeface = Typeface.DEFAULT_BOLD
                contentDescription = "主题色：$name"
                setOnClickListener {
                    prefs.accentColor = color
                    renderAccent()
                }
            }
            swatches.add(sw)
            swatchRow.addView(sw, LinearLayout.LayoutParams(dp(32), dp(32)).apply { marginEnd = dp(10) })
        }
        root.addView(HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false
            addView(swatchRow)
        }, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { bottomMargin = dp(8) })

        val customRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setOnClickListener { openColorPicker() }
        }
        customRow.addView(previewDot, LinearLayout.LayoutParams(dp(24), dp(24)).apply { marginEnd = dp(10) })
        customRow.addView(customLabel, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        customRow.addView(Button(this).apply {
            text = "调色板…"
            setOnClickListener { openColorPicker() }
        })
        root.addView(customRow, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
        ).apply { bottomMargin = dp(14) })

        val rowBackground = TypedValue().also {
            theme.resolveAttribute(android.R.attr.selectableItemBackground, it, true)
        }.resourceId
        val sample = KeyFeedback(this)

        fun setSummary(view: TextView, summary: String?) {
            view.text = summary.orEmpty()
            view.visibility = if (summary.isNullOrEmpty()) View.GONE else View.VISIBLE
        }

        // A label with an optional one-line summary under it.
        fun textBlock(label: String, summary: String?): Pair<LinearLayout, TextView> {
            val head = TextView(this).apply {
                text = label
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                setTextColor(palette.keyText)
            }
            val sub = TextView(this).apply {
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 12.5f)
                setTextColor(palette.subText)
            }
            setSummary(sub, summary)
            val block = LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                addView(head)
                addView(sub)
            }
            return block to sub
        }

        fun addSwitch(
            label: String,
            summary: String?,
            initial: Boolean,
            engine: Boolean = true,
            onToggle: (Boolean) -> Unit
        ) {
            val sw = Switch(this).apply {
                isChecked = initial
                contentDescription = label
                setOnCheckedChangeListener { _, checked ->
                    onToggle(checked)
                    if (engine) prefs.syncToEngine()
                }
            }
            switches.add(sw)
            val (block, _) = textBlock(label, summary)
            root.addView(LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(4), dp(8), dp(4), dp(8))
                setBackgroundResource(rowBackground)
                // The whole row toggles, not only the small switch.
                setOnClickListener { sw.toggle() }
                addView(block, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
                addView(sw)
            })
        }

        fun addAction(label: String, summary: String?, onClick: () -> Unit): TextView {
            val (block, sub) = textBlock(label, summary)
            val arrow = TextView(this).apply {
                text = "›"
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 20f)
                setTextColor(palette.subText)
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            }
            root.addView(LinearLayout(this).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                setPadding(dp(4), dp(12), dp(4), dp(12))
                setBackgroundResource(rowBackground)
                setOnClickListener { onClick() }
                addView(block, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
                addView(arrow)
            })
            return sub
        }

        fun addSlider(
            label: (Int) -> String,
            summary: String?,
            from: Int,
            to: Int,
            step: Int,
            initial: Int,
            onChange: (Int) -> Unit
        ) {
            val start = initial.coerceIn(from, to)
            val (block, _) = textBlock(label(start), summary)
            val head = block.getChildAt(0) as TextView
            val bar = SeekBar(this).apply {
                max = (to - from) / step
                progress = (start - from) / step
                if (Build.VERSION.SDK_INT >= 30) stateDescription = label(start)
                setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
                    override fun onProgressChanged(seekBar: SeekBar?, progress: Int, fromUser: Boolean) {
                        val value = from + progress * step
                        head.text = label(value)
                        if (Build.VERSION.SDK_INT >= 30) seekBar?.stateDescription = label(value)
                        if (fromUser) onChange(value)
                    }

                    override fun onStartTrackingTouch(seekBar: SeekBar?) {}

                    override fun onStopTrackingTouch(seekBar: SeekBar?) {}
                })
            }
            seekBars.add(bar)
            root.addView(LinearLayout(this).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(dp(4), dp(8), dp(4), dp(4))
                addView(block)
                addView(bar, LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
                ))
            })
        }

        addSlider(
            { "键盘高度 $it%" }, "横屏时会自动再降低一些",
            KeyboardMetrics.MIN_HEIGHT_PERCENT, KeyboardMetrics.MAX_HEIGHT_PERCENT, 5,
            prefs.keyboardHeightPercent
        ) { prefs.keyboardHeightPercent = it }
        addSwitch("按键气泡预览", null, prefs.keyPreviewEnabled, engine = false) { prefs.keyPreviewEnabled = it }

        section("按键")
        addSwitch("按键震动", null, prefs.hapticEnabled, engine = false) { prefs.hapticEnabled = it }
        addSlider(
            { "震动强度：${KeyFeedback.VIBRATION_LABELS[it]}" }, null,
            0, KeyFeedback.VIBRATION_LABELS.size - 1, 1, prefs.vibrationLevel
        ) {
            prefs.vibrationLevel = it
            sample.load(prefs)
            sample.keyDown(root)
        }
        addSwitch("按键音", null, prefs.soundEnabled, engine = false) { prefs.soundEnabled = it }
        addSlider({ "按键音量 $it%" }, null, 0, 100, 10, prefs.soundVolume) {
            prefs.soundVolume = it
            sample.load(prefs)
            sample.keyDown(root)
        }
        addSlider(
            { "长按时长 $it 毫秒" }, "长按出符号、按住连续删除之前的等待时间",
            Prefs.LONG_PRESS_MIN_MS, Prefs.LONG_PRESS_MAX_MS, 50, prefs.longPressDelayMs
        ) { prefs.longPressDelayMs = it }
        addSwitch("按住删除键时整词删除", "按住约 2.5 秒后改为一次删一个词", prefs.backspaceByWord, engine = false) {
            prefs.backspaceByWord = it
        }

        section("输入")
        addSwitch("默认中文标点", null, prefs.chinesePunct) { prefs.chinesePunct = it }
        addSwitch("英文自动大写", "按输入框的要求自动大写句首字母", prefs.autoCapitalize, engine = false) {
            prefs.autoCapitalize = it
        }
        fun fuzzySummary(): String {
            val enabled = prefs.fuzzyRules
            val n = NativeEngine.fuzzyRules().count { it.first in enabled }
            return if (n == 0) "未开启" else "已开启 $n 项"
        }
        lateinit var fuzzySub: TextView
        fuzzySub = addAction("模糊音", fuzzySummary()) {
            val rules = NativeEngine.fuzzyRules()
            val enabled = prefs.fuzzyRules
            val checked = BooleanArray(rules.size) { rules[it].first in enabled }
            AlertDialog.Builder(this)
                .setTitle("模糊音")
                .setMultiChoiceItems(rules.map { it.second }.toTypedArray(), checked) { _, which, isChecked ->
                    checked[which] = isChecked
                }
                .setNegativeButton("取消", null)
                .setPositiveButton("确定") { _, _ ->
                    prefs.fuzzyRules = rules.filterIndexed { i, _ -> checked[i] }.map { it.first }.toSet()
                    prefs.syncToEngine()
                    setSummary(fuzzySub, fuzzySummary())
                }
                .show()
        }
        addSwitch("拼写纠错", "自动纠正按错的拼音字母", prefs.typoCorrection) { prefs.typoCorrection = it }
        addSwitch("快捷输入", "rq 日期、sj 时间、xq 星期，v 加数字输入中文数字", prefs.quickInput) {
            prefs.quickInput = it
        }
        addSwitch("自定义短语", null, prefs.customPhrasesEnabled) { prefs.customPhrasesEnabled = it }
        addAction("编辑自定义短语", "输入编码时，短语排在候选第一位") {
            startActivity(Intent(this, CustomPhrasesActivity::class.java))
        }
        addSwitch("联想下一个词", "上屏后在候选栏显示接下来可能输入的词", prefs.predictNext) {
            prefs.predictNext = it
        }
        addSwitch("CS / AI 术语增强", null, prefs.csAiBoost) { prefs.csAiBoost = it }
        addSwitch("神经网络重排（Reranker）", null, prefs.useReranker) { prefs.useReranker = it }
        addSwitch(
            "剪贴板记录", "只在键盘显示时读取，最多保留 20 条；关闭时清空",
            prefs.clipboardHistoryEnabled, engine = false
        ) {
            prefs.clipboardHistoryEnabled = it
            if (!it) ClipboardHistory.clear(this)
        }

        section("学习")
        addSwitch("使用已学词", "关闭后候选不受已学词影响", prefs.learningEnabled) { prefs.learningEnabled = it }
        addSwitch("暂停记录新词", "已学词照常使用，不再记录新词", prefs.learningPaused) { prefs.learningPaused = it }
        addAction("管理已学词", "搜索、删除、导入和导出") {
            startActivity(Intent(this, UserDictActivity::class.java))
        }

        renderAccent()
        setContentView(ScrollView(this).apply { addView(root) })

        ModelManager.addListener(modelListener)
        ModelManager.ensureInitialized(this)
    }

    override fun onResume() {
        super.onResume()
        refreshStatus()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        // The input method picker is a dialog: closing it only gives the window focus back.
        if (hasFocus) refreshStatus()
    }

    override fun onDestroy() {
        ModelManager.removeListener(modelListener)
        super.onDestroy()
    }

    private fun imm(): InputMethodManager = getSystemService(INPUT_METHOD_SERVICE) as InputMethodManager

    private fun refreshStatus() {
        val enabled = try {
            imm().enabledInputMethodList.any { it.packageName == packageName }
        } catch (e: RuntimeException) {
            false
        }
        val defaultIme = Settings.Secure.getString(contentResolver, Settings.Secure.DEFAULT_INPUT_METHOD)
        val current = defaultIme != null &&
            ComponentName.unflattenFromString(defaultIme)?.packageName == packageName
        enabledTv.text = if (enabled) "✓ 已在系统中启用" else "✗ 尚未在系统中启用"
        enableBtn.visibility = if (enabled) View.GONE else View.VISIBLE
        currentTv.text = if (current) "✓ 正在使用 Pyn 拼音" else "✗ 当前输入法不是 Pyn 拼音"
        switchBtn.visibility = if (enabled && !current) View.VISIBLE else View.GONE
        renderStatus(ModelManager.state)
    }

    private fun renderStatus(st: ModelManager.State) {
        retryBtn.visibility = if (st is ModelManager.State.Error) View.VISIBLE else View.GONE
        when (st) {
            is ModelManager.State.Idle -> {
                statusTv.text = "词库模型：等待加载"
                statsTv.text = ""
                showWarning(null)
            }
            is ModelManager.State.Loading -> {
                statusTv.text = "词库模型：${st.stage}"
                val bytes = ModelManager.bundledModelBytes(this)
                statsTv.text = if (bytes > 0) {
                    "首次启动需要解压内置模型（约 ${Formatter.formatShortFileSize(this, bytes)}），请稍候…"
                } else {
                    "首次启动需要解压内置模型，请稍候…"
                }
                showWarning(null)
            }
            is ModelManager.State.Ready -> {
                statusTv.text = "✓ 词库模型已就绪（加载 %.0f 毫秒）".format(st.loadMs)
                ModelManager.runInBackground {
                    val info = NativeEngine.stats()
                    runOnUiThread { renderStats(info) }
                }
            }
            is ModelManager.State.Error -> {
                statusTv.text = "✗ 词库模型加载失败"
                statsTv.text = st.message
                showWarning(null)
            }
        }
    }

    private fun renderStats(info: EngineStats) {
        if (isFinishing || isDestroyed || ModelManager.state !is ModelManager.State.Ready) return
        statsTv.text = "重排：%s · 已学词 %d · 自定义短语 %d 条 · 最近解码 %.1f 毫秒".format(
            if (info.rerankerLoaded && info.useReranker) "开启" else "关闭",
            info.activeVocabWords + info.activeOovWords + info.activeEnglishWords,
            info.customPhrases,
            info.lastLatencyMs
        )
        showWarning(info.userDictWarning)
    }

    private fun showWarning(text: String?) {
        warningTv.text = text.orEmpty()
        warningTv.visibility = if (text.isNullOrEmpty()) View.GONE else View.VISIBLE
    }
}
