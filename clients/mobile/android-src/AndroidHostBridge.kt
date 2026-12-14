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
import android.webkit.JavascriptInterface
import android.webkit.MimeTypeMap
import android.webkit.WebView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import java.io.File
import java.io.FileOutputStream
import java.io.OutputStream
import java.util.UUID
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Android 宿主权限桥接：向 WebView 暴露相机与通知动态权限申请。
 * 挂载为 `window.MeshAndroidHost`，仅由前端 `bridge/tauri.ts` 调用。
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
        private const val COPY_TIMEOUT_MS = 500L
    }

    private class PendingSave(
        val displayName: String,
        val stream: OutputStream,
        val uri: Uri?,
        val file: File?,
    )

    private val pendingSaves = mutableMapOf<String, PendingSave>()
    private val networkMonitor = DefaultNetworkMonitor(activity) {
        KeepAliveService.notifyNetworkChanged()
    }

    /** 绑定当前 WebView 并启动默认网络切换监听，确保未启动前台保活时前后台切网也能立即唤醒重连。 */
    fun startNetworkMonitor() {
        KeepAliveService.bindWebView(webView)
        networkMonitor.register()
    }

    /** Android 13+ 启动时按需申请一次通知权限，避免 Agent 审批/完工通知被系统静默拦截。 */
    fun ensureNotificationPermission() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        val granted = ContextCompat.checkSelfPermission(
            activity,
            Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
        if (!granted) {
            ActivityCompat.requestPermissions(
                activity,
                arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                REQ_NOTIFICATIONS,
            )
        }
    }

    @JavascriptInterface
    fun requestCameraPermission() {
        val granted = ContextCompat.checkSelfPermission(
            activity,
            Manifest.permission.CAMERA,
        ) == PackageManager.PERMISSION_GRANTED
        if (granted) {
            notifyCameraResult(true)
            return
        }
        activity.runOnUiThread {
            ActivityCompat.requestPermissions(
                activity,
                arrayOf(Manifest.permission.CAMERA),
                REQ_CAMERA,
            )
        }
    }

    @JavascriptInterface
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

    @JavascriptInterface
    fun stopKeepAlive() {
        KeepAliveService.stop(activity)
    }

    @JavascriptInterface
    fun deviceModel(): String {
        val model = Build.MODEL?.trim().orEmpty()
        return model.take(32)
    }

    @JavascriptInterface
    fun isIgnoringBatteryOptimizations(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M) return true
        val pm = activity.getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return true
        return pm.isIgnoringBatteryOptimizations(activity.packageName)
    }

    @SuppressLint("BatteryLife")
    @JavascriptInterface
    fun requestIgnoreBatteryOptimizations(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.M) return true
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

    @JavascriptInterface
    fun openExternal(url: String?): Boolean {
        val clean = url?.trim().orEmpty()
        val lower = clean.lowercase()
        if (!(lower.startsWith("https://") || lower.startsWith("http://"))) return false
        if (clean.any { it.isISOControl() }) return false
        val parsed = Uri.parse(clean)
        if (parsed.host.isNullOrBlank()) return false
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

    @JavascriptInterface
    fun copyText(text: String?): Boolean {
        val value = text ?: return false
        if (Looper.myLooper() == Looper.getMainLooper()) {
            return writeClipboardOnMain(value)
        }
        if (activity.isFinishing || activity.isDestroyed) {
            Log.w(TAG, "写入剪贴板失败：页面正在关闭或已销毁")
            return false
        }
        val copied = AtomicBoolean(false)
        val latch = CountDownLatch(1)
        try {
            activity.runOnUiThread {
                try {
                    if (activity.isFinishing || activity.isDestroyed) {
                        Log.w(TAG, "主线程写入剪贴板中止：页面已不可用")
                        return@runOnUiThread
                    }
                    copied.set(writeClipboardOnMain(value))
                } finally {
                    latch.countDown()
                }
            }
        } catch (err: Exception) {
            Log.w(TAG, "切主线程写入剪贴板失败：${err.message ?: "未知错误"}", err)
            return false
        }
        val completed = try {
            latch.await(COPY_TIMEOUT_MS, TimeUnit.MILLISECONDS)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            Log.w(TAG, "等待主线程写入剪贴板被中断")
            return false
        }
        if (!completed) {
            Log.w(TAG, "等待主线程写入剪贴板超时（${COPY_TIMEOUT_MS}ms）")
            return false
        }
        return copied.get()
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

    @JavascriptInterface
    @Synchronized
    fun beginSaveFile(rawName: String?, rawMime: String?): String {
        if (pendingSaves.size >= 8) return "err:同时进行的下载任务过多，请稍后重试"
        val safeName = sanitizeFileName(rawName)
        // Android 10+ MediaStore 拒绝带 `;charset=...` 参数的 MIME 类型，必须先剥离参数只保留主/子类型。
        val baseMime = rawMime?.substringBefore(';')?.trim().orEmpty()
        val safeMime = baseMime.takeIf { it != "application/octet-stream" && it.contains("/") && !it.any { ch -> ch.isISOControl() } }
            ?: MimeTypeMap.getSingleton().getMimeTypeFromExtension(safeName.substringAfterLast('.', "").lowercase())
            ?: "application/octet-stream"
        return try {
            val token = UUID.randomUUID().toString()
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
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
                pendingSaves[token] = PendingSave(safeName, stream, uri, null)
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
                pendingSaves[token] = PendingSave(safeName, stream, null, part)
            }
            "ok:$token"
        } catch (e: Exception) {
            "err:创建下载文件失败：${e.message ?: "未知错误"}"
        }
    }

    @JavascriptInterface
    @Synchronized
    fun writeSaveFileChunk(token: String?, base64Chunk: String?): String {
        val key = token?.trim().orEmpty()
        val entry = pendingSaves[key] ?: return "下载会话不存在或已结束"
        val payload = base64Chunk.orEmpty()
        if (payload.isEmpty()) return ""
        if (payload.length > MAX_SAVE_CHUNK_CHARS) {
            abortSaveFile(key)
            return "下载分片超过大小上限"
        }
        return try {
            entry.stream.write(Base64.decode(payload, Base64.DEFAULT))
            ""
        } catch (e: Exception) {
            abortSaveFile(key)
            "写入文件失败：${e.message ?: "未知错误"}"
        }
    }

    @JavascriptInterface
    @Synchronized
    fun finishSaveFile(token: String?): String {
        val key = token?.trim().orEmpty()
        val entry = pendingSaves.remove(key) ?: return "err:下载会话不存在或已结束"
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
                return "ok:$actualName"
            }
            if (entry.file != null) {
                val target = uniqueLocalFile(entry.file.parentFile ?: activity.filesDir, entry.displayName)
                if (!entry.file.renameTo(target)) throw java.io.IOException("无法发布下载文件")
                return "ok:${target.name}"
            }
            "ok:${entry.displayName}"
        } catch (e: Exception) {
            cleanupPendingSave(entry)
            "err:完成文件保存失败：${e.message ?: "未知错误"}"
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

    @JavascriptInterface
    @Synchronized
    fun abortSaveFile(token: String?) {
        val key = token?.trim().orEmpty()
        val entry = pendingSaves.remove(key) ?: return
        cleanupPendingSave(entry)
    }

    @Synchronized
    fun destroy() {
        networkMonitor.unregister()
        KeepAliveService.unbindWebView(webView)
        val keys = pendingSaves.keys.toList()
        for (key in keys) {
            pendingSaves.remove(key)?.let { cleanupPendingSave(it) }
        }
    }

    private fun cleanupPendingSave(entry: PendingSave) {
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
        }.trimStart('.', ' ').trim()
        if (cleaned.isEmpty()) return "download"
        if (cleaned.length <= 120) return cleaned
        val dot = cleaned.lastIndexOf('.')
        if (dot in 1 until cleaned.length - 1) {
            val ext = cleaned.substring(dot).take(16)
            val stem = cleaned.substring(0, dot).take((120 - ext.length).coerceAtLeast(1))
            return "$stem$ext"
        }
        return cleaned.take(120)
    }

    private fun uniqueLocalFile(dir: File, name: String): File {
        var candidate = File(dir, name)
        if (!candidate.exists()) return candidate
        val dot = name.lastIndexOf('.')
        val stem = if (dot > 0) name.substring(0, dot) else name
        val ext = if (dot > 0) name.substring(dot) else ""
        for (i in 1..999) {
            candidate = File(dir, "$stem ($i)$ext")
            if (!candidate.exists()) return candidate
        }
        return File(dir, "${stem}_${System.currentTimeMillis()}$ext")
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
