package com.pyn.ime

import android.content.Context
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.io.File
import java.io.FileOutputStream
import java.io.InputStream
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

object ModelManager {
    private const val TAG = "PynModelManager"
    private const val MODEL_NAME = "ime_model.bin"
    private const val RERANKER_NAME = "reranker.bin"
    private const val USER_DICT_NAME = "user_dict.tsv"
    private const val CUSTOM_PHRASES_NAME = "custom_phrases.txt"
    /** Which app build extracted the model files, and their sizes: a mismatch re-extracts them. */
    private const val STAMP_NAME = "models.stamp"
    private const val HEADER_BYTES = 16
    /** Learned words are saved after this many commits... */
    private const val COMMITS_PER_SAVE = 20
    /** ...or at the latest this long after the first unsaved one. */
    private const val SAVE_DELAY_MS = 30_000L

    sealed class State {
        data object Idle : State()
        data class Loading(val stage: String) : State()
        data class Ready(val loadMs: Float, val rerankerLoaded: Boolean) : State()
        data class Error(val message: String) : State()
    }

    @Volatile
    var state: State = State.Idle
        private set

    private val mainHandler = Handler(Looper.getMainLooper())
    private val listeners = CopyOnWriteArrayList<(State) -> Unit>()
    private val executor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "pyn-engine-loader").apply { isDaemon = true }
    }

    @Volatile
    private var started = false

    private val unsavedCommits = AtomicInteger(0)
    private val saveScheduled = AtomicBoolean(false)
    private val delayedSave = Runnable {
        saveScheduled.set(false)
        saveUserDictAsync()
    }

    fun addListener(listener: (State) -> Unit) {
        listeners.add(listener)
        mainHandler.post { listener(state) }
    }

    fun removeListener(listener: (State) -> Unit) {
        listeners.remove(listener)
    }

    private fun updateState(newState: State) {
        state = newState
        mainHandler.post {
            for (l in listeners) {
                l(newState)
            }
        }
    }

    fun customPhrasesFile(context: Context): File = File(context.applicationContext.filesDir, CUSTOM_PHRASES_NAME)

    /** Size of the bundled model files in bytes (what the first start extracts), or 0 if unknown. */
    fun bundledModelBytes(context: Context): Long =
        listOf(MODEL_NAME, RERANKER_NAME).sumOf { assetSize(context, "models/$it").coerceAtLeast(0L) }

    /** Loads the engine once per process; also retries after a failed load. */
    fun ensureInitialized(context: Context) {
        val appCtx = context.applicationContext
        // Already loaded: skip JNI (it would wait on the engine lock during a decode).
        if (state is State.Ready) return
        if (NativeEngine.isReady()) {
            if (state !is State.Ready) {
                val st = NativeEngine.stats()
                updateState(State.Ready(0f, st.rerankerLoaded))
            }
            return
        }
        synchronized(this) {
            if (started) return
            started = true
        }
        updateState(State.Loading("正在准备词库…"))
        executor.execute { load(appCtx) }
    }

    private fun load(appCtx: Context) {
        try {
            val modelsDir = File(appCtx.filesDir, "models").apply { mkdirs() }
            var res = initEngine(appCtx, modelsDir, forceExtract = false)
            if (!res.ok && res.error != null && File(modelsDir, MODEL_NAME).isFile) {
                // The extracted copy may be damaged or from another build: extract again, once.
                Log.w(TAG, "engine init failed (${res.error}); extracting the model again")
                updateState(State.Loading("正在修复词库模型…"))
                res = initEngine(appCtx, modelsDir, forceExtract = true)
            }
            if (res.ok) {
                Prefs(appCtx).syncToEngine()
                NativeEngine.loadCustomPhrases(customPhrasesFile(appCtx).absolutePath)
                Log.i(TAG, "Pyn engine ready in ${res.loadMs}ms (reranker=${res.rerankerLoaded})")
                updateState(State.Ready(res.loadMs, res.rerankerLoaded))
            } else {
                synchronized(this) { started = false }
                val err = res.error ?: "未知加载错误"
                Log.e(TAG, "Pyn engine init failed: $err")
                updateState(State.Error(err))
            }
        } catch (t: Throwable) {
            synchronized(this) { started = false }
            Log.e(TAG, "ModelManager failure", t)
            updateState(State.Error(t.message ?: t.javaClass.simpleName))
        }
    }

    private fun initEngine(context: Context, modelsDir: File, forceExtract: Boolean): InitResult {
        val stampFile = File(modelsDir, STAMP_NAME)
        val expectedStamp = buildStamp(context)
        val stampOk = !forceExtract && stampFile.isFile &&
            runCatching { stampFile.readText() }.getOrNull() == expectedStamp
        if (!stampOk) {
            stampFile.delete()
            updateState(State.Loading("正在解压词库模型…"))
        }
        val modelFile = extractAssetIfNeeded(context, "models/$MODEL_NAME", File(modelsDir, MODEL_NAME), stampOk)
            ?: return InitResult(false, 0f, false, "未找到内置模型 $MODEL_NAME，请重新安装")
        val rerankerFile = extractAssetIfNeeded(
            context, "models/$RERANKER_NAME", File(modelsDir, RERANKER_NAME), stampOk
        )
        if (!stampOk) stampFile.writeText(expectedStamp)
        updateState(State.Loading("正在加载词库模型…"))
        return NativeEngine.init(
            modelPath = modelFile.absolutePath,
            rerankerPath = rerankerFile?.absolutePath ?: "",
            userDictPath = File(context.filesDir, USER_DICT_NAME).absolutePath
        )
    }

    /**
     * Copies a bundled asset to [destFile] unless an intact copy from this app build is there:
     * same stamp, same size and the same header bytes.
     */
    private fun extractAssetIfNeeded(context: Context, assetPath: String, destFile: File, trustStamp: Boolean): File? {
        val expectedSize = assetSize(context, assetPath)
        if (trustStamp && destFile.isFile && expectedSize > 0 && destFile.length() == expectedSize &&
            headerMatches(context, assetPath, destFile)
        ) {
            return destFile
        }
        val input = try {
            context.assets.open(assetPath)
        } catch (_: Throwable) {
            return null
        }
        val tmp = File(destFile.parentFile, "${destFile.name}.tmp")
        input.use { src ->
            FileOutputStream(tmp).use { dst ->
                val buf = ByteArray(256 * 1024)
                while (true) {
                    val n = src.read(buf)
                    if (n <= 0) break
                    dst.write(buf, 0, n)
                }
                dst.fd.sync()
            }
        }
        if (expectedSize > 0 && tmp.length() != expectedSize) {
            tmp.delete()
            throw IllegalStateException("解压 ${destFile.name} 不完整，请检查存储空间")
        }
        if (destFile.exists()) {
            destFile.delete()
        }
        if (!tmp.renameTo(destFile)) {
            throw IllegalStateException("无法写入 ${destFile.name}")
        }
        return destFile
    }

    private fun assetSize(context: Context, assetPath: String): Long = try {
        context.assets.openFd(assetPath).use { it.length }
    } catch (_: Throwable) {
        -1L
    }

    private fun headerMatches(context: Context, assetPath: String, file: File): Boolean = try {
        val expected = context.assets.open(assetPath).use { readHeader(it) }
        val actual = file.inputStream().use { readHeader(it) }
        expected.isNotEmpty() && expected.contentEquals(actual)
    } catch (_: Throwable) {
        false
    }

    private fun readHeader(input: InputStream): ByteArray {
        val buf = ByteArray(HEADER_BYTES)
        var n = 0
        while (n < buf.size) {
            val r = input.read(buf, n, buf.size - n)
            if (r <= 0) break
            n += r
        }
        return buf.copyOf(n)
    }

    private fun buildStamp(context: Context): String {
        val info = packageInfo(context)
        val version = if (info == null) 0L else versionCodeOf(info)
        return listOf(
            version,
            info?.lastUpdateTime ?: 0L,
            assetSize(context, "models/$MODEL_NAME"),
            assetSize(context, "models/$RERANKER_NAME")
        ).joinToString("|")
    }

    private fun packageInfo(context: Context): PackageInfo? = try {
        if (Build.VERSION.SDK_INT >= 33) {
            context.packageManager.getPackageInfo(context.packageName, PackageManager.PackageInfoFlags.of(0))
        } else {
            legacyPackageInfo(context)
        }
    } catch (_: Throwable) {
        null
    }

    @Suppress("DEPRECATION")
    private fun legacyPackageInfo(context: Context): PackageInfo =
        context.packageManager.getPackageInfo(context.packageName, 0)

    @Suppress("DEPRECATION")
    private fun versionCodeOf(info: PackageInfo): Long =
        if (Build.VERSION.SDK_INT >= 28) info.longVersionCode else info.versionCode.toLong()

    /**
     * Called after every commit: the learned words are written every [COMMITS_PER_SAVE] commits,
     * or [SAVE_DELAY_MS] after the first unsaved one, on a background thread.
     */
    fun noteCommit() {
        if (unsavedCommits.incrementAndGet() >= COMMITS_PER_SAVE) {
            saveUserDictAsync()
        } else if (saveScheduled.compareAndSet(false, true)) {
            mainHandler.postDelayed(delayedSave, SAVE_DELAY_MS)
        }
    }

    fun saveUserDictAsync() {
        unsavedCommits.set(0)
        if (saveScheduled.getAndSet(false)) mainHandler.removeCallbacks(delayedSave)
        executor.execute {
            if (NativeEngine.isReady()) {
                NativeEngine.saveUserDict()
            }
        }
    }

    /** Runs [block] on the background loader thread (dictionary management from settings). */
    fun runInBackground(block: () -> Unit) {
        executor.execute(block)
    }
}
