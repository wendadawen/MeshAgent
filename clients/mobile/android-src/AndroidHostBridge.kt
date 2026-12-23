package dev.meshagent.mobile

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.Looper
import android.os.PowerManager
import android.provider.MediaStore
import android.provider.Settings
import android.util.Base64
import android.util.Log
import android.webkit.MimeTypeMap
import android.webkit.WebView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.view.WindowCompat
import java.io.File
import java.io.FileOutputStream
import java.io.OutputStream
import java.util.Locale
import java.util.UUID
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/** 在主线程同步执行短操作：主线程直调，子线程限时等待并正确恢复中断标志。 */
internal fun <T> runOnUiThreadBlocking(
    activity: Activity,
    timeoutMs: Long,
    onUnavailable: T,
    onTimeout: T,
    block: () -> T,
): T {
    if (activity.isFinishing || activity.isDestroyed) return onUnavailable
    if (Looper.myLooper() == Looper.getMainLooper()) return block()
    val result = AtomicReference(onUnavailable)
    val latch = CountDownLatch(1)
    try {
        activity.runOnUiThread {
            try {
                if (!activity.isFinishing && !activity.isDestroyed) {
                    result.set(block())
                }
            } finally {
                latch.countDown()
            }
        }
    } catch (_: Exception) {
        return onUnavailable
    }
    val completed = try {
        latch.await(timeoutMs, TimeUnit.MILLISECONDS)
    } catch (_: InterruptedException) {
        Thread.currentThread().interrupt()
        return onUnavailable
    }
    return if (completed) result.get() else onTimeout
}

/**
 * Android 宿主原生能力桥接：仅由 `AndroidBridgeDispatcher` 经源锁定 `WebViewCompat.addWebMessageListener`
 * 通道调用，严禁经 `addJavascriptInterface` 暴露给任意 iframe。
 */
class AndroidHostBridge(
    private val activity: Activity,
    private val webView: WebView,
) {
    companion object {
        private const val TAG = "MeshAndroidHost"
        private const val REQ_CAMERA = 4101
        private const val REQ_NOTIFICATIONS = 4102
        private const val MAX_SAVE_CHUNK_CHARS = 512 * 1024
        private const val MAX_PENDING_SAVES = 8
        private const val MAX_NAME_BYTES = 240
        private const val MAX_EXT_BYTES = 32
        private const val COPY_TIMEOUT_MS = 500L
        private val saveCleanup = Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "mesh-save-cleanup").apply { isDaemon = true }
        }
        private val SAFE_MIME_REGEX = Regex("^[a-z0-9.+-]+/[a-z0-9.+-]+$")
    }

    private class PendingSave(
        val displayName: String,
        val stream: OutputStream,
        val uri: Uri?,
        val file: File?,
        val ioLock: Any = Any(),
        var closed: Boolean = false,
    )

    // 锁序约定：savesLock 仅短暂保护 map 与世代号，严禁在持有 entry.ioLock 时反取 savesLock。
    private val savesLock = Any()
    private val publishLock = Any()
    private var savesGeneration = 0L
    private var destroyed = false
    private val pendingSaves = mutableMapOf<String, PendingSave>()
    private val networkMonitorHeld = AtomicBoolean(false)

    /** 绑定当前 WebView 并获取进程级单实例网络切换监听。 */
    fun startNetworkMonitor() {
        KeepAliveService.bindWebView(webView)
        if (networkMonitorHeld.compareAndSet(false, true)) {
            DefaultNetworkMonitor.acquire(activity)
        }
    }

    /** Android 13+ 启动时按需申请一次通知权限，避免 Agent 审批/完工通知被系统静默拦截。 */
    fun ensureNotificationPermission() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        if (activity.isFinishing || activity.isDestroyed) return
        val granted = ContextCompat.checkSelfPermission(
            activity,
            Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
        if (!granted && !activity.isFinishing && !activity.isDestroyed) {
            ActivityCompat.requestPermissions(
                activity,
                arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                REQ_NOTIFICATIONS,
            )
        }
    }

    fun requestCameraPermission() {
        val granted = ContextCompat.checkSelfPermission(
            activity,
            Manifest.permission.CAMERA,
        ) == PackageManager.PERMISSION_GRANTED
        if (granted) {
            notifyCameraResult(true)
            return
        }
        if (activity.isFinishing || activity.isDestroyed) return
        activity.runOnUiThread {
            if (activity.isFinishing || activity.isDestroyed) return@runOnUiThread
            ActivityCompat.requestPermissions(
                activity,
                arrayOf(Manifest.permission.CAMERA),
                REQ_CAMERA,
            )
        }
    }

    fun startKeepAlive(title: String?, text: String?) {
        val cleanText = text?.trim().orEmpty()
        if (cleanText.isEmpty()) {
            KeepAliveService.stop(activity)
            return
        }
        KeepAliveService.startOrUpdate(
            activity,
            title?.trim().orEmpty(),
            cleanText,
        )
    }

    fun stopKeepAlive() {
        KeepAliveService.stop(activity)
    }

    fun deviceModel(): String {
        val model = Build.MODEL?.trim().orEmpty()
        return model.take(32)
    }

    fun isIgnoringBatteryOptimizations(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M) return true
        val pm = activity.getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return true
        return pm.isIgnoringBatteryOptimizations(activity.packageName)
    }

    @SuppressLint("BatteryLife")
    fun requestIgnoreBatteryOptimizations(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M) return true
        if (activity.isFinishing || activity.isDestroyed) return false
        val direct = Intent(
            Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS,
            Uri.parse("package:${activity.packageName}"),
        ).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        return try {
            activity.startActivity(direct)
            true
        } catch (_: Exception) {
            if (activity.isFinishing || activity.isDestroyed) return false
            try {
                val fallback = Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                activity.startActivity(fallback)
                true
            } catch (_: Exception) {
                false
            }
        }
    }

    fun openExternal(url: String?): Boolean {
        val clean = url?.trim().orEmpty()
        val lower = clean.lowercase(Locale.ROOT)
        if (!(lower.startsWith("https://") || lower.startsWith("http://"))) return false
        if (clean.any { it.isISOControl() }) return false
        val parsed = Uri.parse(clean)
        val scheme = parsed.scheme?.lowercase(Locale.ROOT)
        val host = parsed.host
        if (scheme != "https" && scheme != "http") return false
        if (parsed.userInfo != null
            || !parsed.encodedUserInfo.isNullOrEmpty()
            || parsed.authority?.contains('@') == true
            || host.isNullOrBlank()
            || host.any { it.isWhitespace() }
        ) {
            return false
        }
        if (activity.isFinishing || activity.isDestroyed) return false
        return try {
            val intent = Intent(Intent.ACTION_VIEW, parsed).apply {
                addCategory(Intent.CATEGORY_BROWSABLE)
                addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            }
            activity.startActivity(intent)
            true
        } catch (_: Exception) {
            false
        }
    }

    fun copyText(text: String?): Boolean {
        val value = text ?: return false
        return runOnUiThreadBlocking(activity, COPY_TIMEOUT_MS, false, false) {
            writeClipboardOnMain(value)
        }
    }

    private fun writeClipboardOnMain(value: String): Boolean {
        return try {
            val cm = activity.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
            if (cm == null) {
                Log.w(TAG, "写入剪贴板失败：系统剪贴板服务不可用")
                return false
            }
            cm.setPrimaryClip(ClipData.newPlainText("MeshAgent", value))
            true
        } catch (err: Exception) {
            Log.w(TAG, "写入剪贴板异常：${err.message ?: "未知错误"}", err)
            false
        }
    }

    fun currentSavesGeneration(): Long = synchronized(savesLock) { savesGeneration }

    fun beginSaveFile(rawName: String?, rawMime: String?, expectedEpoch: Long): String {
        val epoch = synchronized(savesLock) {
            if (destroyed) return "err:页面已关闭"
            if (savesGeneration != expectedEpoch) {
                return "err:页面已重载，下载任务已取消"
            }
            if (pendingSaves.size >= MAX_PENDING_SAVES) {
                return "err:同时进行的下载任务过多，请稍后重试"
            }
            savesGeneration
        }
        val safeName = sanitizeFileName(rawName)
        // Android 10+ MediaStore 拒绝带 `;charset=...` 参数的 MIME 类型，剥离参数并严格校验主/子类型。
        val baseMime = rawMime?.substringBefore(';')?.trim()?.lowercase(Locale.ROOT).orEmpty()
        val safeMime = baseMime
            .takeIf { it != "application/octet-stream" && SAFE_MIME_REGEX.matches(it) }
            ?: MimeTypeMap.getSingleton()
                .getMimeTypeFromExtension(safeName.substringAfterLast('.', "").lowercase(Locale.ROOT))
            ?: "application/octet-stream"
        return try {
            val token = UUID.randomUUID().toString()
            val entry = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                val resolver = activity.contentResolver
                val values = ContentValues().apply {
                    put(MediaStore.Downloads.DISPLAY_NAME, safeName)
                    put(MediaStore.Downloads.MIME_TYPE, safeMime)
                    put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
                    put(MediaStore.Downloads.IS_PENDING, 1)
                }
                val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                    ?: return "err:无法在系统下载目录创建文件"
                val stream = try {
                    resolver.openOutputStream(uri)
                } catch (e: Exception) {
                    resolver.delete(uri, null, null)
                    return "err:打开输出流失败：${e.message ?: "未知错误"}"
                }
                if (stream == null) {
                    resolver.delete(uri, null, null)
                    return "err:无法写入目标文件"
                }
                PendingSave(safeName, stream, uri, null)
            } else {
                val dir = activity.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
                    ?: activity.filesDir
                if (!dir.exists()) dir.mkdirs()
                val part = File.createTempFile(".meshagent-download-", ".part", dir)
                val stream = try {
                    FileOutputStream(part)
                } catch (e: Exception) {
                    part.delete()
                    throw e
                }
                PendingSave(safeName, stream, null, part)
            }
            val rejectReason = synchronized(savesLock) {
                when {
                    savesGeneration != epoch -> "err:页面已重载，下载任务已取消"
                    pendingSaves.size >= MAX_PENDING_SAVES -> "err:同时进行的下载任务过多，请稍后重试"
                    else -> {
                        pendingSaves[token] = entry
                        null
                    }
                }
            }
            if (rejectReason != null) {
                cleanupPendingSave(entry)
                return rejectReason
            }
            "ok:$token"
        } catch (e: Exception) {
            "err:创建下载文件失败：${e.message ?: "未知错误"}"
        }
    }

    fun writeSaveFileChunk(token: String?, base64Chunk: String?): String {
        val key = token?.trim().orEmpty()
        val entry = synchronized(savesLock) { pendingSaves[key] } ?: return "下载会话不存在或已结束"
        val payload = base64Chunk.orEmpty()
        if (payload.isEmpty()) return ""
        if (payload.length > MAX_SAVE_CHUNK_CHARS) {
            abortSaveFile(key)
            return "下载分片超过大小上限"
        }
        val decoded = try {
            Base64.decode(payload, Base64.DEFAULT)
        } catch (e: Exception) {
            abortSaveFile(key)
            return "写入文件失败：${e.message ?: "未知错误"}"
        }
        var writeError: String? = null
        try {
            synchronized(entry.ioLock) {
                if (entry.closed) return "下载会话不存在或已结束"
                entry.stream.write(decoded)
            }
        } catch (e: Exception) {
            writeError = "写入文件失败：${e.message ?: "未知错误"}"
        }
        if (writeError != null) {
            abortSaveFile(key)
            return writeError
        }
        return ""
    }

    fun finishSaveFile(token: String?): String {
        val key = token?.trim().orEmpty()
        val entry = synchronized(savesLock) { pendingSaves.remove(key) }
            ?: return "err:下载会话不存在或已结束"
        synchronized(entry.ioLock) {
            if (entry.closed) return "err:下载会话不存在或已结束"
            entry.closed = true
            return try {
                entry.stream.flush()
                entry.stream.close()
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && entry.uri != null) {
                    val doneValues = ContentValues().apply {
                        put(MediaStore.Downloads.IS_PENDING, 0)
                    }
                    if (activity.contentResolver.update(entry.uri, doneValues, null, null) != 1) {
                        throw java.io.IOException("无法发布下载文件")
                    }
                    val actualName = queryDisplayName(entry.uri) ?: entry.displayName
                    "ok:$actualName"
                } else if (entry.file != null) {
                    val target = publishLocalFileNoOverwrite(
                        entry.file,
                        entry.file.parentFile ?: activity.filesDir,
                        entry.displayName,
                    )
                    "ok:${target.name}"
                } else {
                    "ok:${entry.displayName}"
                }
            } catch (e: Exception) {
                cleanupPendingSaveLocked(entry)
                "err:完成文件保存失败：${e.message ?: "未知错误"}"
            }
        }
    }

    private fun queryDisplayName(uri: Uri): String? {
        return try {
            activity.contentResolver.query(
                uri,
                arrayOf(MediaStore.MediaColumns.DISPLAY_NAME),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst()) cursor.getString(0)?.takeIf { it.isNotBlank() } else null
            }
        } catch (_: Exception) {
            null
        }
    }

    fun abortSaveFile(token: String?) {
        val key = token?.trim().orEmpty()
        val entry = synchronized(savesLock) { pendingSaves.remove(key) } ?: return
        cleanupPendingSave(entry)
    }

    /** 取消并清理全部未完成下载（递增世代号防在途创建竞态，用于 WebView 刷新、重建或销毁）。 */
    fun abortAllSaveFiles() {
        val drained = synchronized(savesLock) {
            savesGeneration += 1
            pendingSaves.values.toList().also { pendingSaves.clear() }
        }
        // Activity 线程只摘除令牌，不等待文件锁或 MediaStore I/O。
        if (drained.isNotEmpty()) saveCleanup.execute {
            for (entry in drained) cleanupPendingSave(entry)
        }
    }

    fun destroy() {
        synchronized(savesLock) {
            if (destroyed) return
            destroyed = true
        }
        if (networkMonitorHeld.compareAndSet(true, false)) {
            DefaultNetworkMonitor.release()
        }
        KeepAliveService.unbindWebView(webView)
        abortAllSaveFiles()
    }

    private fun cleanupPendingSave(entry: PendingSave) {
        synchronized(entry.ioLock) {
            if (entry.closed) return
            entry.closed = true
            cleanupPendingSaveLocked(entry)
        }
    }

    private fun cleanupPendingSaveLocked(entry: PendingSave) {
        try {
            entry.stream.close()
        } catch (_: Exception) {
        }
        if (entry.uri != null) {
            try {
                activity.contentResolver.delete(entry.uri, null, null)
            } catch (_: Exception) {
            }
        }
        if (entry.file != null) {
            try {
                entry.file.delete()
            } catch (_: Exception) {
            }
        }
    }

    private fun utf8ByteLen(codePoint: Int): Int = when {
        codePoint <= 0x7F -> 1
        codePoint <= 0x7FF -> 2
        codePoint <= 0xFFFF -> 3
        else -> 4
    }

    /** 按 UTF-8 字节上限截断并严格对齐码点边界（不拆代理对，与桌面端 `file_saves.rs` 一致）。 */
    private fun truncateUtf8(text: String, maxBytes: Int): String {
        if (maxBytes <= 0 || text.isEmpty()) return ""
        var bytes = 0
        var offset = 0
        while (offset < text.length) {
            val cp = text.codePointAt(offset)
            val cpBytes = utf8ByteLen(cp)
            if (bytes + cpBytes > maxBytes) break
            bytes += cpBytes
            offset += Character.charCount(cp)
        }
        return text.substring(0, offset)
    }

    private fun sanitizeFileName(raw: String?): String {
        val base = raw
            ?.replace('\\', '/')
            ?.substringAfterLast('/')
            ?.trim()
            .orEmpty()
        val cleaned = buildString {
            for (ch in base) {
                if (ch.isISOControl() || ch in "/\\:*?\"<>|") continue
                append(ch)
            }
        }.trim { it == '.' || it.isWhitespace() }
        if (cleaned.isEmpty()) return "download"
        val safe = cleaned
        if (safe.toByteArray(Charsets.UTF_8).size <= MAX_NAME_BYTES) return safe
        val dot = safe.lastIndexOf('.')
        if (dot in 1 until safe.length - 1) {
            val ext = truncateUtf8(safe.substring(dot), MAX_EXT_BYTES)
            val extBytes = ext.toByteArray(Charsets.UTF_8).size
            val stem = truncateUtf8(safe.substring(0, dot), (MAX_NAME_BYTES - extBytes).coerceAtLeast(1))
            val combined = "$stem$ext".trim { it == '.' || it.isWhitespace() }
            return combined.ifEmpty { "download" }
        }
        return truncateUtf8(safe, MAX_NAME_BYTES)
            .trimEnd { it == '.' || it.isWhitespace() }
            .ifEmpty { "download" }
    }

    private fun publishLocalFileNoOverwrite(part: File, dir: File, name: String): File {
        val dot = name.lastIndexOf('.')
        val stem = if (dot > 0) name.substring(0, dot) else name
        val ext = if (dot > 0) name.substring(dot) else ""
        synchronized(publishLock) {
            for (i in 0..999) {
                val target = File(dir, if (i == 0) name else "$stem ($i)$ext")
                // createNewFile 对应 O_CREAT | O_EXCL，原子抢占新文件名避免覆盖已有文件。
                if (!target.createNewFile()) continue
                if (part.renameTo(target)) return target
                target.delete()
                throw java.io.IOException("无法发布下载文件")
            }
            val fallback = File(dir, "${stem}_${System.currentTimeMillis()}$ext")
            if (!fallback.createNewFile()) throw java.io.IOException("同名文件过多")
            if (part.renameTo(fallback)) return fallback
            fallback.delete()
            throw java.io.IOException("无法发布下载文件")
        }
    }

    fun setSystemTheme(dark: Boolean) {
        activity.runOnUiThread {
            if (activity.isFinishing || activity.isDestroyed) return@runOnUiThread
            val window = activity.window ?: return@runOnUiThread
            // 与 clients/ui/src/styles/tokens.css 的 --color-bg-side 保持单一真源。
            val bg = if (dark) 0xFF0E0E10.toInt() else 0xFFF2F2F4.toInt()
            window.decorView.setBackgroundColor(bg)
            val controller = WindowCompat.getInsetsController(window, window.decorView)
            controller.isAppearanceLightStatusBars = !dark
            controller.isAppearanceLightNavigationBars = !dark
        }
    }

    fun onRequestPermissionsResult(requestCode: Int, grantResults: IntArray) {
        if (requestCode != REQ_CAMERA) return
        val granted = grantResults.isNotEmpty() && grantResults[0] == PackageManager.PERMISSION_GRANTED
        notifyCameraResult(granted)
    }

    private fun notifyCameraResult(granted: Boolean) {
        val flag = if (granted) "true" else "false"
        activity.runOnUiThread {
            if (activity.isFinishing || activity.isDestroyed) return@runOnUiThread
            webView.evaluateJavascript(
                "(function(){try{window.__meshCameraPermissionResult&&window.__meshCameraPermissionResult($flag)}catch(e){}})()",
                null,
            )
        }
    }
}
