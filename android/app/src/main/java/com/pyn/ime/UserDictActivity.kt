package com.pyn.ime

import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.Editable
import android.text.TextWatcher
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.view.inputmethod.EditorInfo
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import java.io.File
import java.io.IOException
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/**
 * Learned words: search, delete, clear, export and import (through the system file picker).
 * Engine calls run on the background loader thread, never on the UI thread.
 */
class UserDictActivity : Activity() {

    companion object {
        private const val REQ_EXPORT = 1
        private const val REQ_IMPORT = 2
        private const val PAGE_SIZE = 100
        /** Anything larger is certainly not a dictionary export. */
        private const val MAX_IMPORT_BYTES = 32L * 1024 * 1024
    }

    private lateinit var palette: KeyboardPalette
    private lateinit var summaryTv: TextView
    private lateinit var listLayout: LinearLayout
    private lateinit var moreBtn: Button
    private val handler = Handler(Looper.getMainLooper())
    private val reloadRunnable = Runnable { reload() }
    private var query = ""
    private var loadedCount = 0
    private var total = 0
    /** Bumped by every new search, so an older result arriving late is dropped. */
    private var generation = 0

    private fun dp(v: Int): Int = (v * resources.displayMetrics.density).toInt()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        title = "管理已学词"
        palette = KeyboardTheme.current(this)
        ModelManager.ensureInitialized(this)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(16), dp(12), dp(16), dp(8))
        }
        val actions = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL }
        fun action(label: String, onClick: () -> Unit) {
            actions.addView(Button(this).apply {
                text = label
                setOnClickListener { onClick() }
            }, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
        }
        action("导出") { startExport() }
        action("导入") { startImport() }
        action("清空") { confirmClear() }
        root.addView(actions)

        val search = EditText(this).apply {
            hint = "搜索词或拼音"
            isSingleLine = true
            imeOptions = EditorInfo.IME_ACTION_SEARCH
            addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}

                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) {}

                override fun afterTextChanged(s: Editable?) {
                    query = s?.toString()?.trim().orEmpty()
                    handler.removeCallbacks(reloadRunnable)
                    handler.postDelayed(reloadRunnable, 250L)
                }
            })
        }
        root.addView(search, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT
        ))
        summaryTv = TextView(this).apply {
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
            setTextColor(palette.subText)
            setPadding(dp(4), dp(6), dp(4), dp(6))
        }
        root.addView(summaryTv)
        listLayout = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        moreBtn = Button(this).apply {
            text = "加载更多"
            visibility = View.GONE
            setOnClickListener { load(append = true) }
        }
        val content = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            addView(listLayout)
            addView(moreBtn)
        }
        root.addView(ScrollView(this).apply { addView(content) }, LinearLayout.LayoutParams(
            LinearLayout.LayoutParams.MATCH_PARENT, 0, 1f
        ))
        setContentView(root)
        reload()
    }

    override fun onDestroy() {
        handler.removeCallbacks(reloadRunnable)
        super.onDestroy()
    }

    private fun reload() {
        generation++
        loadedCount = 0
        listLayout.removeAllViews()
        moreBtn.visibility = View.GONE
        load(append = false)
    }

    private fun load(append: Boolean) {
        val gen = generation
        val q = query
        val offset = if (append) loadedCount else 0
        moreBtn.isEnabled = false
        if (!append) summaryTv.text = "正在读取…"
        ModelManager.runInBackground {
            val page = if (NativeEngine.isReady()) NativeEngine.listUserWords(q, offset, PAGE_SIZE) else null
            runOnUiThread {
                if (gen == generation && !isFinishing && !isDestroyed) showPage(page)
            }
        }
    }

    private fun showPage(page: UserWordPage?) {
        moreBtn.isEnabled = true
        if (page == null) {
            summaryTv.text = "词库还没加载好，请稍后再试"
            moreBtn.visibility = View.GONE
            return
        }
        page.items.forEach { listLayout.addView(wordRow(it)) }
        loadedCount += page.items.size
        total = page.total
        renderSummary()
        moreBtn.visibility = if (page.items.isNotEmpty() && loadedCount < total) View.VISIBLE else View.GONE
    }

    private fun renderSummary() {
        summaryTv.text = when {
            total > 0 && query.isEmpty() -> "共 $total 个已学词"
            total > 0 -> "找到 $total 个"
            query.isEmpty() -> "还没有已学词"
            else -> "没有匹配的词"
        }
    }

    private fun wordRow(word: UserWord): View {
        val texts = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            addView(TextView(this@UserDictActivity).apply {
                text = word.text
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
                setTextColor(palette.keyText)
            })
            addView(TextView(this@UserDictActivity).apply {
                text = describe(word)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 12.5f)
                setTextColor(palette.subText)
            })
        }
        return LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(dp(4), dp(4), 0, dp(4))
            tag = word.text
            addView(texts, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            addView(Button(this@UserDictActivity).apply {
                text = "删除"
                contentDescription = "删除 ${word.text}"
                setOnClickListener { confirmDelete(word) }
            })
        }
    }

    private fun describe(word: UserWord): String {
        val parts = ArrayList<String>()
        if (word.pinyin.isNotEmpty()) parts.add(word.pinyin)
        parts.add(
            when (word.kind) {
                "phrase" -> "词语"
                "new_word" -> "新词"
                "english" -> "英文"
                else -> word.kind
            }
        )
        parts.add("约 ${Math.round(word.count).coerceAtLeast(1)} 次")
        if (!word.active) parts.add("未生效")
        return parts.filter { it.isNotEmpty() }.joinToString(" · ")
    }

    private fun confirmDelete(word: UserWord) {
        AlertDialog.Builder(this)
            .setMessage("删除「${word.text}」？")
            .setNegativeButton("取消", null)
            .setPositiveButton("删除") { _, _ ->
                ModelManager.runInBackground {
                    val removed = NativeEngine.forgetUserWord(word.text)
                    if (removed > 0) NativeEngine.saveUserDict()
                    runOnUiThread {
                        if (isFinishing || isDestroyed) return@runOnUiThread
                        if (removed > 0) removeRows(word.text, removed) else toast("没有删除任何词")
                    }
                }
            }
            .show()
    }

    private fun removeRows(text: String, removed: Int) {
        for (i in listLayout.childCount - 1 downTo 0) {
            if (listLayout.getChildAt(i).tag == text) {
                listLayout.removeViewAt(i)
                loadedCount = (loadedCount - 1).coerceAtLeast(0)
            }
        }
        total = (total - removed).coerceAtLeast(0)
        renderSummary()
    }

    private fun confirmClear() {
        AlertDialog.Builder(this)
            .setTitle("清空已学词？")
            .setMessage("将删除全部已学词，无法撤销。需要的话请先导出。")
            .setNegativeButton("取消", null)
            .setPositiveButton("清空") { _, _ ->
                ModelManager.runInBackground {
                    val res = NativeEngine.clearUserDict()
                    runOnUiThread {
                        if (isFinishing || isDestroyed) return@runOnUiThread
                        toast(if (res.ok) "已清空" else failureText(res, "清空失败"))
                        reload()
                    }
                }
            }
            .show()
    }

    private fun startExport() {
        val stamp = SimpleDateFormat("yyyyMMdd", Locale.US).format(Date())
        pickFile(Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "text/tab-separated-values"
            putExtra(Intent.EXTRA_TITLE, "pyn_user_dict_$stamp.tsv")
        }, REQ_EXPORT)
    }

    private fun startImport() {
        pickFile(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            putExtra(Intent.EXTRA_MIME_TYPES, arrayOf("text/*", "application/octet-stream"))
        }, REQ_IMPORT)
    }

    private fun pickFile(intent: Intent, request: Int) {
        try {
            startActivityForResult(intent, request)
        } catch (e: ActivityNotFoundException) {
            toast("没有可用的文件管理器")
        }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        val uri = data?.data ?: return
        if (resultCode != RESULT_OK) return
        when (requestCode) {
            REQ_EXPORT -> exportTo(uri)
            REQ_IMPORT -> importFrom(uri)
        }
    }

    private fun exportTo(uri: Uri) {
        val tmp = File(cacheDir, "user_dict_export.tsv")
        ModelManager.runInBackground {
            val res = NativeEngine.exportUserDict(tmp.path)
            val message = if (!res.ok) {
                failureText(res, "导出失败")
            } else {
                try {
                    val out = contentResolver.openOutputStream(uri, "w") ?: throw IOException("无法写入所选文件")
                    out.use { o -> tmp.inputStream().use { it.copyTo(o) } }
                    "已导出"
                } catch (e: Exception) {
                    "导出失败：${e.message ?: e.javaClass.simpleName}"
                }
            }
            tmp.delete()
            runOnUiThread { toast(message) }
        }
    }

    private fun importFrom(uri: Uri) {
        val tmp = File(cacheDir, "user_dict_import.tsv")
        ModelManager.runInBackground {
            val message = try {
                copyLimited(uri, tmp)
                val res = NativeEngine.importUserDict(tmp.path)
                if (res.ok) {
                    NativeEngine.saveUserDict()
                    buildString {
                        append("已导入：新增 ${res.added} 个，合并 ${res.merged} 个")
                        if (res.skipped > 0) append("，跳过 ${res.skipped} 行")
                    }
                } else {
                    failureText(res, "导入失败")
                }
            } catch (e: Exception) {
                "导入失败：${e.message ?: e.javaClass.simpleName}"
            } finally {
                tmp.delete()
            }
            runOnUiThread {
                if (isFinishing || isDestroyed) return@runOnUiThread
                toast(message, long = true)
                reload()
            }
        }
    }

    /** Copies the picked file to [dest], refusing anything far larger than a dictionary. */
    private fun copyLimited(uri: Uri, dest: File) {
        val input = contentResolver.openInputStream(uri) ?: throw IOException("无法读取所选文件")
        input.use { src ->
            dest.outputStream().use { out ->
                val buf = ByteArray(64 * 1024)
                var copied = 0L
                while (true) {
                    val n = src.read(buf)
                    if (n < 0) break
                    copied += n
                    if (copied > MAX_IMPORT_BYTES) throw IOException("文件太大")
                    out.write(buf, 0, n)
                }
            }
        }
    }

    private fun failureText(res: DictResult, prefix: String): String = when (res.errorKind) {
        "unsupported" -> "$prefix：当前版本还不支持"
        "not_ready" -> "$prefix：词库还没加载好"
        else -> if (res.error.isNullOrEmpty()) prefix else "$prefix：${res.error}"
    }

    private fun toast(text: String, long: Boolean = false) {
        Toast.makeText(this, text, if (long) Toast.LENGTH_LONG else Toast.LENGTH_SHORT).show()
    }
}
