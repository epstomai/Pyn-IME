package com.pyn.ime

import android.app.Activity
import android.os.Bundle
import android.text.InputType
import android.util.TypedValue
import android.view.Gravity
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import java.io.File
import java.io.FileOutputStream
import java.io.IOException

/**
 * Editor for custom phrases, kept in the app's private files as a Rime `custom_phrase.txt` style
 * file (`text<TAB>code[<TAB>weight]`). Lines typed as "短语 编码" (a space instead of the TAB) are
 * converted when saving. Saving happens on the button and when leaving the page; the engine then
 * reloads the file.
 */
class CustomPhrasesActivity : Activity() {

    companion object {
        /** "短语 编码" or "短语 编码 权重" written with spaces. */
        private val SPACED_LINE = Regex("""^(.*\S)\s+([A-Za-z]+)(?:\s+(-?\d+))?$""")
    }

    private lateinit var editor: EditText
    private lateinit var statusTv: TextView
    /** Editor text as last loaded or saved; null if the file could not be read (then nothing is saved). */
    private var savedText: String? = null

    private fun dp(v: Int): Int = (v * resources.displayMetrics.density).toInt()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        title = "自定义短语"
        val palette = KeyboardTheme.current(this)
        ModelManager.ensureInitialized(this)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(12), dp(16), dp(12))
        }
        root.addView(TextView(this).apply {
            text = "每行一条：短语、空格、编码，例如「我的邮箱 yx」。输入编码时，短语排在候选第一位。\n" +
                "短语里可用 \$date、\$cdate、\$time、\$weekday 插入当前日期、时间和星期；# 开头的行是注释。"
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
            setTextColor(palette.subText)
            setPadding(0, 0, 0, dp(8))
        })
        editor = EditText(this).apply {
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE or
                InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            gravity = Gravity.TOP or Gravity.START
            isVerticalScrollBarEnabled = true
            isEnabled = false
        }
        root.addView(editor, LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f))
        statusTv = TextView(this).apply {
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 12.5f)
            setTextColor(palette.subText)
        }
        root.addView(LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            addView(statusTv, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            addView(Button(this@CustomPhrasesActivity).apply {
                text = "保存"
                setOnClickListener { save(manual = true) }
            })
        })
        setContentView(root)
        load()
    }

    override fun onPause() {
        super.onPause()
        save(manual = false)
    }

    private fun load() {
        val file = ModelManager.customPhrasesFile(this)
        val text = try {
            if (file.isFile) file.readText() else ""
        } catch (e: IOException) {
            statusTv.text = "读取失败：${e.message}"
            return
        }
        savedText = text
        editor.setText(text)
        editor.hint = "我的邮箱 yx"
        editor.isEnabled = true
        statusTv.text = countText(text)
    }

    private fun save(manual: Boolean) {
        val previous = savedText ?: return
        val typed = editor.text.toString()
        if (typed == previous && !manual) return
        val text = normalize(typed)
        val file = ModelManager.customPhrasesFile(this)
        try {
            writeAtomically(file, text)
        } catch (e: IOException) {
            toast("保存失败：${e.message}")
            return
        }
        savedText = text
        if (text != typed) {
            val cursor = editor.selectionStart
            editor.setText(text)
            editor.setSelection(cursor.coerceIn(0, text.length))
        }
        statusTv.text = countText(text)
        ModelManager.runInBackground {
            val count = NativeEngine.loadCustomPhrases(file.absolutePath)
            if (manual) {
                runOnUiThread {
                    toast(if (count != null) "已保存，共 $count 条短语" else "已保存，词库加载后生效")
                }
            }
        }
    }

    /** Converts lines written with spaces to the TAB form; a YAML header and comments stay as written. */
    private fun normalize(text: String): String {
        val lines = text.lines()
        val headerEnd = lines.indexOfFirst { it.trimEnd() == "..." }
        val out = lines.mapIndexed { i, line ->
            val trimmed = line.trimEnd()
            val keep = i <= headerEnd || trimmed.isBlank() || trimmed.trimStart().startsWith("#") ||
                '\t' in trimmed
            val match = if (keep) null else SPACED_LINE.matchEntire(trimmed)
            if (match == null) {
                trimmed
            } else {
                val (phrase, code, weight) = match.destructured
                if (weight.isEmpty()) "$phrase\t$code" else "$phrase\t$code\t$weight"
            }
        }.joinToString("\n").trimEnd()
        return if (out.isEmpty()) "" else out + "\n"
    }

    private fun writeAtomically(file: File, text: String) {
        val tmp = File(file.parentFile, "${file.name}.tmp")
        FileOutputStream(tmp).use { out ->
            out.write(text.toByteArray(Charsets.UTF_8))
            out.fd.sync()
        }
        if (!tmp.renameTo(file)) {
            tmp.delete()
            throw IOException("无法写入 ${file.name}")
        }
    }

    private fun countText(text: String): String {
        val n = text.lines().count { line ->
            val t = line.trim()
            t.isNotEmpty() && !t.startsWith("#") && '\t' in line
        }
        return if (n == 0) "还没有短语" else "$n 条短语"
    }

    private fun toast(text: String) {
        Toast.makeText(this, text, Toast.LENGTH_SHORT).show()
    }
}
