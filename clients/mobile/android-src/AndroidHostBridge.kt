package dev.meshagent.mobile

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.app.NotificationManager
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.Looper
import android.os.Message
import android.os.PowerManager
import android.provider.MediaStore
import android.provider.Settings
import android.util.Log
import android.view.View
import android.webkit.ConsoleMessage
import android.webkit.GeolocationPermissions
import android.webkit.JsPromptResult
import android.webkit.JsResult
import android.webkit.MimeTypeMap
import android.webkit.PermissionRequest
import android.webkit.ValueCallback
import android.webkit.WebChromeClient
import android.webkit.WebView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import androidx.core.view.WindowCompat
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeoutException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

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
    val task = FutureTask<T> {
        if (activity.isFinishing || activity.isDestroyed) onUnavailable else block()
    }
    return try {
        activity.runOnUiThread(task)
        task.get(timeoutMs, TimeUnit.MILLISECONDS)
    } catch (_: TimeoutException) {
        task.cancel(false)
        onTimeout
    } catch (_: InterruptedException) {
        task.cancel(false)
        Thread.currentThread().interrupt()
        onUnavailable
    } catch (_: Exception) {
        onUnavailable
    }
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
        private const val PERM_PREFS = "mesh_permissions"
        private const val KEY_NOTIF_PROMPTED_ONCE = "notif_prompted_once"
    }

    private val fileSaver = AndroidFileSaver(activity)
    private val networkMonitorHeld = AtomicBoolean(false)
    private val permPrefs = activity.getSharedPreferences(PERM_PREFS, Context.MODE_PRIVATE)
    private var activePermissionReq: Int? = null
    private var pendingCameraPermission = false
    private var pendingNotifPermission = false
    private var jsCameraPending = false
    private var chooserCameraCallback: ((Boolean) -> Unit)? = null

    /** 绑定当前 WebView 并获取进程级单实例网络切换监听。 */
    fun startNetworkMonitor() {
        KeepAliveService.bindWebView(webView)
        if (networkMonitorHeld.compareAndSet(false, true)) {
            if (!DefaultNetworkMonitor.acquire(activity)) {
                networkMonitorHeld.set(false)
            }
        }
    }

    /** Android 13+ 仅自动询问一次通知权限（拒绝后持久化记录不再反复打扰），并与相机授权严格串行。 */
    fun ensureNotificationPermission() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        if (activity.isFinishing || activity.isDestroyed) return
        activity.runOnUiThread {
            if (activity.isFinishing || activity.isDestroyed) return@runOnUiThread
            val granted = ContextCompat.checkSelfPermission(
                activity,
                Manifest.permission.POST_NOTIFICATIONS,
            ) == PackageManager.PERMISSION_GRANTED
            if (granted || permPrefs.getBoolean(KEY_NOTIF_PROMPTED_ONCE, false)) return@runOnUiThread
            if (activePermissionReq != null) {
                pendingNotifPermission = true
                return@runOnUiThread
            }
            activePermissionReq = REQ_NOTIFICATIONS
            try {
                ActivityCompat.requestPermissions(activity, arrayOf(Manifest.permission.POST_NOTIFICATIONS), REQ_NOTIFICATIONS)
                permPrefs.edit().putBoolean(KEY_NOTIF_PROMPTED_ONCE, true).apply()
            } catch (err: Exception) {
                Log.w(TAG, "发起通知权限请求失败: ${err.message}")
                activePermissionReq = null
                drainPendingPermissions()
            }
        }
    }

    fun notificationsEnabled(): Boolean {
        val manager = activity.getSystemService(NotificationManager::class.java) ?: return false
        return manager.areNotificationsEnabled() && manager.getNotificationChannel("default")?.importance != NotificationManager.IMPORTANCE_NONE
    }

    fun openNotificationSettings() = activity.startActivity(
        Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, activity.packageName),
    )

    private fun hasCameraPermission(): Boolean = ContextCompat.checkSelfPermission(
        activity,
        Manifest.permission.CAMERA,
    ) == PackageManager.PERMISSION_GRANTED

    private fun launchCameraPermissionIfIdle() {
        if (activePermissionReq == REQ_CAMERA) return
        if (activePermissionReq != null) {
            pendingCameraPermission = true
            return
        }
        activePermissionReq = REQ_CAMERA
        try {
            ActivityCompat.requestPermissions(activity, arrayOf(Manifest.permission.CAMERA), REQ_CAMERA)
        } catch (err: Exception) {
            Log.w(TAG, "发起相机权限请求失败: ${err.message}")
            activePermissionReq = null
            val notifyJs = jsCameraPending
            jsCameraPending = false
            val chooserCb = chooserCameraCallback
            chooserCameraCallback = null
            if (notifyJs) notifyCameraResult(false)
            chooserCb?.invoke(false)
            drainPendingPermissions()
        }
    }

    fun requestCameraPermission() {
        if (hasCameraPermission()) {
            notifyCameraResult(true)
            return
        }
        if (activity.isFinishing || activity.isDestroyed) {
            notifyCameraResult(false)
            return
        }
        activity.runOnUiThread {
            if (activity.isFinishing || activity.isDestroyed) {
                notifyCameraResult(false)
                return@runOnUiThread
            }
            if (hasCameraPermission()) {
                notifyCameraResult(true)
                return@runOnUiThread
            }
            jsCameraPending = true
            launchCameraPermissionIfIdle()
        }
    }

    /** 文件选择器拍照/录像复用同一串行权限队列，防止与通知或 JS 扫码请求并发互踩。 */
    internal fun requestCameraPermissionForChooser(onResult: (Boolean) -> Unit) {
        if (hasCameraPermission()) {
            onResult(true)
            return
        }
        if (activity.isFinishing || activity.isDestroyed) {
            onResult(false)
            return
        }
        activity.runOnUiThread {
            if (activity.isFinishing || activity.isDestroyed) {
                onResult(false)
                return@runOnUiThread
            }
            if (hasCameraPermission()) {
                onResult(true)
                return@runOnUiThread
            }
            chooserCameraCallback?.invoke(false)
            chooserCameraCallback = onResult
            launchCameraPermissionIfIdle()
        }
    }

    /** 取消文件选择器挂起的相机授权回调，防止切回普通选图后仍误弹相机权限框。 */
    internal fun cancelChooserCameraPermission() {
        val clear = {
            val cb = chooserCameraCallback
            chooserCameraCallback = null
            if (!jsCameraPending) pendingCameraPermission = false
            cb?.invoke(false)
        }
        if (Looper.myLooper() == Looper.getMainLooper()) {
            clear()
        } else {
            activity.runOnUiThread { clear() }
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
        activePermissionReq = null
        pendingCameraPermission = false
        pendingNotifPermission = false
        jsCameraPending = false
        chooserCameraCallback?.invoke(false)
        chooserCameraCallback = null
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
        if (activePermissionReq == requestCode) {
            activePermissionReq = null
        }
        if (requestCode == REQ_CAMERA) {
            val granted = grantResults.isNotEmpty() && grantResults[0] == PackageManager.PERMISSION_GRANTED && hasCameraPermission()
            val notifyJs = jsCameraPending
            jsCameraPending = false
            val chooserCb = chooserCameraCallback
            chooserCameraCallback = null
            if (notifyJs) notifyCameraResult(granted)
            chooserCb?.invoke(granted)
        }
        if (requestCode == REQ_CAMERA || requestCode == REQ_NOTIFICATIONS) {
            drainPendingPermissions()
        }
    }

    private fun drainPendingPermissions() {
        if (pendingCameraPermission) {
            pendingCameraPermission = false
            if (jsCameraPending || chooserCameraCallback != null) launchCameraPermissionIfIdle()
        } else if (pendingNotifPermission) {
            pendingNotifPermission = false
            ensureNotificationPermission()
        }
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

/**
 * 代理包裹 Wry `RustWebChromeClient`：保留原有弹窗/权限/控制台/标题回调，
 * 并接管 `onShowFileChooser` 维护单槽 `pendingFileCallback` 且消除所有非空断言 NPE。
 */
internal class MeshWebChromeClient(
    private val delegate: WebChromeClient,
    private val activity: TauriActivity,
    private val host: AndroidHostBridge,
) : WebChromeClient() {
    private var pendingFileCallback: ValueCallback<Array<Uri>>? = null

    fun cancelPending() {
        host.cancelChooserCameraPermission()
        val cb = pendingFileCallback ?: return
        pendingFileCallback = null
        try { cb.onReceiveValue(null) } catch (_: Exception) { }
    }

    private fun resolvePending(target: ValueCallback<Array<Uri>>, value: Array<Uri>?) {
        if (pendingFileCallback !== target) return
        pendingFileCallback = null
        try { target.onReceiveValue(value) } catch (_: Exception) { }
    }

    override fun onShowFileChooser(
        webView: WebView?,
        filePathCallback: ValueCallback<Array<Uri>>?,
        fileChooserParams: FileChooserParams?,
    ): Boolean {
        cancelPending()
        if (filePathCallback == null || fileChooserParams == null || activity.isFinishing || activity.isDestroyed) {
            try { filePathCallback?.onReceiveValue(null) } catch (_: Exception) { }
            return true
        }
        pendingFileCallback = filePathCallback
        val acceptTypes = fileChooserParams.acceptTypes ?: emptyArray()
        val captureEnabled = fileChooserParams.isCaptureEnabled
        val capturePhoto = captureEnabled && acceptTypes.any { it.equals("image/*", ignoreCase = true) }
        val captureVideo = captureEnabled && acceptTypes.any { it.equals("video/*", ignoreCase = true) }
        if (!(capturePhoto || captureVideo)) {
            launchFilePicker(filePathCallback, fileChooserParams)
            return true
        }
        val hasCamera = ContextCompat.checkSelfPermission(activity, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
        if (hasCamera) {
            launchCaptureOrPicker(filePathCallback, fileChooserParams, captureVideo)
            return true
        }
        host.requestCameraPermissionForChooser { granted ->
            if (pendingFileCallback !== filePathCallback) return@requestCameraPermissionForChooser
            val confirmed = granted &&
                ContextCompat.checkSelfPermission(activity, Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
            if (confirmed && !activity.isFinishing && !activity.isDestroyed) {
                launchCaptureOrPicker(filePathCallback, fileChooserParams, captureVideo)
            } else {
                resolvePending(filePathCallback, null)
            }
        }
        return true
    }

    private fun launchCaptureOrPicker(callback: ValueCallback<Array<Uri>>, params: FileChooserParams, isVideo: Boolean) {
        val launched = if (isVideo) launchVideoCapture(callback) else launchImageCapture(callback)
        if (!launched) launchFilePicker(callback, params)
    }

    private fun launchImageCapture(callback: ValueCallback<Array<Uri>>): Boolean {
        val intent = Intent(MediaStore.ACTION_IMAGE_CAPTURE)
        if (intent.resolveActivity(activity.packageManager) == null) return false
        val uri = try {
            val stamp = SimpleDateFormat("yyyyMMdd_HHmmss", Locale.US).format(Date())
            val dir = activity.getExternalFilesDir(Environment.DIRECTORY_PICTURES) ?: return false
            val file = File.createTempFile("JPEG_${stamp}_", ".jpg", dir)
            FileProvider.getUriForFile(activity, "${activity.packageName}.fileprovider", file)
        } catch (_: Exception) {
            return false
        }
        intent.putExtra(MediaStore.EXTRA_OUTPUT, uri)
        return try {
            activity.launchActivityForResult(intent) { result ->
                resolvePending(callback, if (result?.resultCode == Activity.RESULT_OK) arrayOf(uri) else null)
            }
            true
        } catch (_: Exception) {
            false
        }
    }

    private fun launchVideoCapture(callback: ValueCallback<Array<Uri>>): Boolean {
        val intent = Intent(MediaStore.ACTION_VIDEO_CAPTURE)
        if (intent.resolveActivity(activity.packageManager) == null) return false
        return try {
            activity.launchActivityForResult(intent) { result ->
                val uri = result?.data?.data
                resolvePending(callback, if (result?.resultCode == Activity.RESULT_OK && uri != null) arrayOf(uri) else null)
            }
            true
        } catch (_: Exception) {
            false
        }
    }

    private fun launchFilePicker(callback: ValueCallback<Array<Uri>>, params: FileChooserParams) {
        val intent = try { params.createIntent() } catch (_: Exception) { resolvePending(callback, null); return }
        if (params.mode == FileChooserParams.MODE_OPEN_MULTIPLE) intent.putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        val acceptTypes = params.acceptTypes ?: emptyArray()
        val intentType = intent.type
        if (acceptTypes.size > 1 || intentType?.startsWith(".") == true) {
            val validTypes = resolveValidMimeTypes(acceptTypes)
            if (validTypes.isNotEmpty()) {
                intent.putExtra(Intent.EXTRA_MIME_TYPES, validTypes)
                if (intentType?.startsWith(".") == true) intent.type = validTypes[0]
            } else if (intentType?.startsWith(".") == true) {
                intent.type = "*/*"
            }
        }
        try {
            activity.launchActivityForResult(intent) { result ->
                val out = if (result?.resultCode == Activity.RESULT_OK) {
                    val resultIntent = result.data
                    val clip = resultIntent?.clipData
                    if (clip != null && clip.itemCount > 0) {
                        val list = ArrayList<Uri>(clip.itemCount)
                        for (i in 0 until clip.itemCount) clip.getItemAt(i)?.uri?.let { list.add(it) }
                        list.toTypedArray()
                    } else {
                        FileChooserParams.parseResult(Activity.RESULT_OK, resultIntent)?.filterNotNull()?.toTypedArray()
                    }
                } else {
                    null
                }
                resolvePending(callback, out?.takeIf { it.isNotEmpty() })
            }
        } catch (_: Exception) {
            resolvePending(callback, null)
        }
    }

    private fun resolveValidMimeTypes(rawTypes: Array<String>): Array<String> {
        val valid = ArrayList<String>()
        val mtm = MimeTypeMap.getSingleton()
        for (raw in rawTypes) {
            val mime = raw.trim()
            if (mime.isEmpty()) continue
            val resolved = if (mime.startsWith(".")) mtm.getMimeTypeFromExtension(mime.substring(1).lowercase(Locale.ROOT)) else mime
            if (!resolved.isNullOrBlank() && !valid.contains(resolved)) valid.add(resolved)
        }
        return valid.toTypedArray()
    }

    override fun onProgressChanged(view: WebView?, newProgress: Int) = delegate.onProgressChanged(view, newProgress)
    override fun onReceivedTitle(view: WebView?, title: String?) { if (view != null && title != null) delegate.onReceivedTitle(view, title) }
    override fun onReceivedIcon(view: WebView?, icon: Bitmap?) = delegate.onReceivedIcon(view, icon)
    override fun onReceivedTouchIconUrl(view: WebView?, url: String?, precomposed: Boolean) = delegate.onReceivedTouchIconUrl(view, url, precomposed)
    override fun onShowCustomView(view: View?, callback: CustomViewCallback?) { if (view != null && callback != null) delegate.onShowCustomView(view, callback) }
    override fun onHideCustomView() = delegate.onHideCustomView()
    override fun onCreateWindow(view: WebView?, isDialog: Boolean, isUserGesture: Boolean, resultMsg: Message?): Boolean =
        delegate.onCreateWindow(view, isDialog, isUserGesture, resultMsg)
    override fun onRequestFocus(view: WebView?) = delegate.onRequestFocus(view)
    override fun onCloseWindow(window: WebView?) = delegate.onCloseWindow(window)
    override fun onJsAlert(view: WebView?, url: String?, message: String?, result: JsResult?): Boolean =
        if (view != null && url != null && message != null && result != null) delegate.onJsAlert(view, url, message, result) else { result?.cancel(); true }
    override fun onJsConfirm(view: WebView?, url: String?, message: String?, result: JsResult?): Boolean =
        if (view != null && url != null && message != null && result != null) delegate.onJsConfirm(view, url, message, result) else { result?.cancel(); true }
    override fun onJsPrompt(view: WebView?, url: String?, message: String?, defaultValue: String?, result: JsPromptResult?): Boolean =
        if (view != null && url != null && message != null && result != null) delegate.onJsPrompt(view, url, message, defaultValue.orEmpty(), result) else { result?.cancel(); true }
    override fun onJsBeforeUnload(view: WebView?, url: String?, message: String?, result: JsResult?): Boolean =
        delegate.onJsBeforeUnload(view, url, message, result)
    override fun onGeolocationPermissionsShowPrompt(origin: String?, callback: GeolocationPermissions.Callback?) {
        if (origin != null && callback != null) delegate.onGeolocationPermissionsShowPrompt(origin, callback)
    }
    override fun onGeolocationPermissionsHidePrompt() = delegate.onGeolocationPermissionsHidePrompt()
    override fun onPermissionRequest(request: PermissionRequest?) { if (request != null) delegate.onPermissionRequest(request) }
    override fun onPermissionRequestCanceled(request: PermissionRequest?) { if (request != null) delegate.onPermissionRequestCanceled(request) }
    override fun onConsoleMessage(consoleMessage: ConsoleMessage?): Boolean = if (consoleMessage != null) delegate.onConsoleMessage(consoleMessage) else false
    override fun getDefaultVideoPoster(): Bitmap? = delegate.defaultVideoPoster
    override fun getVideoLoadingProgressView(): View? = delegate.videoLoadingProgressView
    override fun getVisitedHistory(callback: ValueCallback<Array<String>>?) = delegate.getVisitedHistory(callback)
}
