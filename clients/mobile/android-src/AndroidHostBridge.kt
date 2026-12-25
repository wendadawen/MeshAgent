package dev.meshagent.mobile

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Looper
import android.os.PowerManager
import android.provider.Settings
import android.util.Log
import android.webkit.WebView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.view.WindowCompat
import java.util.Locale
import java.util.concurrent.CountDownLatch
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
        private const val COPY_TIMEOUT_MS = 500L
    }

    private val fileSaver = AndroidFileSaver(activity)
    private val networkMonitorHeld = AtomicBoolean(false)

    /** 绑定当前 WebView 并获取进程级单实例网络切换监听。 */
    fun startNetworkMonitor() {
        KeepAliveService.bindWebView(webView)
        if (networkMonitorHeld.compareAndSet(false, true)) {
            if (!DefaultNetworkMonitor.acquire(activity)) {
                networkMonitorHeld.set(false)
            }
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
        val pm = activity.getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return true
        return pm.isIgnoringBatteryOptimizations(activity.packageName)
    }

    @SuppressLint("BatteryLife")
    fun requestIgnoreBatteryOptimizations(): Boolean {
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

    fun currentSavesGeneration(): Long = fileSaver.currentGeneration()

    fun beginSaveFile(rawName: String?, rawMime: String?, expectedEpoch: Long): String =
        fileSaver.beginSave(rawName, rawMime, expectedEpoch)

    fun writeSaveFileChunk(token: String?, base64Chunk: String?): String =
        fileSaver.writeChunk(token, base64Chunk)

    fun finishSaveFile(token: String?): String = fileSaver.finishSave(token)

    fun abortSaveFile(token: String?) = fileSaver.abortSave(token)

    /** 取消并清理全部未完成下载（递增世代号防在途创建竞态，用于 WebView 刷新、重建或销毁）。 */
    fun abortAllSaveFiles() = fileSaver.abortAll()

    fun destroy() {
        if (networkMonitorHeld.compareAndSet(true, false)) {
            DefaultNetworkMonitor.release()
        }
        KeepAliveService.unbindWebView(webView)
        fileSaver.destroy()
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
