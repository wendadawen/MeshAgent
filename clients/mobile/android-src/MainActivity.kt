package dev.meshagent.mobile

import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.net.http.SslError
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.Message
import android.os.SystemClock
import android.util.Log
import android.view.KeyEvent
import android.view.ViewGroup
import android.widget.Button
import android.webkit.ClientCertRequest
import android.webkit.HttpAuthHandler
import android.webkit.RenderProcessGoneDetail
import android.webkit.SafeBrowsingResponse
import android.webkit.SslErrorHandler
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.lifecycle.Lifecycle
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import java.util.concurrent.atomic.AtomicBoolean

class MainActivity : TauriActivity() {
    companion object {
        private const val TAG = "MeshMainActivity"
        private const val NOTIF_ID_EXTRA = "NotificationId"
        private const val NOTIF_OBJ_EXTRA = "LocalNotficationObject"
        private const val NOTIF_ACTION_EXTRA = "NotificationUserAction"
        private const val NOTIF_REPEAT_EXTRA = "NotificationRepeating"
        private const val NOTIF_REMOTE_INPUT_EXTRA = "NotificationRemoteInput"
        // 与 crates/connector/src/notify/target.rs 的 FIRST_NOTIFICATION_ID 对齐，绝不触碰 41001 保活条。
        private const val FIRST_ALERT_NOTIFICATION_ID = 50_000
        private const val STATE_PENDING_NOTIFY_ID = "meshPendingNotifyId"
        private const val BACK_PRESS_TIMEOUT_MS = 700L
        private const val RENDERER_CRASH_WINDOW_MS = 10_000L
        private const val MAX_RENDERER_RETRIES = 2
        private val meshStalePurgedOnce = AtomicBoolean(false)
        @Volatile private var meshPluginLoadedOnce = false
        private var meshLastRendererCrashAtMs = 0L
        private var rendererFailures = 0
    }

    private var meshUpdater: ApkUpdater? = null
    private var meshHost: AndroidHostBridge? = null
    private var meshBridgeDispatcher: AndroidBridgeDispatcher? = null
    private var meshBackCallback: OnBackPressedCallback? = null
    private var meshWebChromeClient: MeshWebChromeClient? = null
    private var meshWebView: WebView? = null
    private var meshWebViewCreated = false
    private var meshPluginsReady = false
    private var meshPendingNotifyIntent: Intent? = null
    private var meshPendingBackTimeout: Runnable? = null
    private var meshRendererRecoveryScheduled = false
    private val meshMainHandler = Handler(Looper.getMainLooper())

    override fun onCreate(savedInstanceState: Bundle?) {
        // 只转交已过滤的整数 ID，定位目标由 Rust 按已发记录认领。
        val launchId = extractTapNotifyId(intent)
            ?: savedInstanceState?.getInt(STATE_PENDING_NOTIFY_ID)?.takeIf { it >= FIRST_ALERT_NOTIFICATION_ID }
        clearNotificationExtras(intent)
        if (launchId != null) setIntent(buildSyntheticTapIntent(launchId))
        if (meshStalePurgedOnce.compareAndSet(false, true)) {
            purgeStaleAlertNotifications()
        }
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        val pendingId = extractPendingNotifyId()
        if (pendingId != null && pendingId >= FIRST_ALERT_NOTIFICATION_ID) {
            outState.putInt(STATE_PENDING_NOTIFY_ID, pendingId)
        }
        super.onSaveInstanceState(outState)
    }

    private fun buildSyntheticTapIntent(notifId: Int): Intent = Intent(Intent.ACTION_MAIN).apply {
        putExtra(NOTIF_ID_EXTRA, notifId)
        putExtra(NOTIF_ACTION_EXTRA, "tap")
        putExtra(NOTIF_OBJ_EXTRA, "{\"id\":$notifId}")
    }

    private fun extractTapNotifyId(candidate: Intent?): Int? = try {
        if (candidate != null && Intent.ACTION_MAIN == candidate.action && candidate.getStringExtra(NOTIF_ACTION_EXTRA) == "tap") {
            candidate.getIntExtra(NOTIF_ID_EXTRA, Int.MIN_VALUE).takeIf { it >= FIRST_ALERT_NOTIFICATION_ID }
        } else {
            null
        }
    } catch (_: Exception) {
        null
    }

    private fun extractPendingNotifyId(): Int? =
        extractTapNotifyId(meshPendingNotifyIntent) ?: if (meshPluginsReady) null else extractTapNotifyId(intent)

    // Android 端 tauri-plugin-notification 的 getActive() 会将非字符串 extra 序列化为 null，
    // 导致 Rust ActiveNotification(HashMap<String, String>) 反序列化 100% 失败；
    // 进程冷启动且 Rust 运行时初始化前直接经 NotificationManager 清理旧提醒通知。
    private fun purgeStaleAlertNotifications() {
        try {
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
            for (sbn in nm.activeNotifications) {
                if (sbn.id >= FIRST_ALERT_NOTIFICATION_ID) {
                    if (sbn.tag == null) {
                        nm.cancel(sbn.id)
                    } else {
                        nm.cancel(sbn.tag, sbn.id)
                    }
                }
            }
        } catch (err: Exception) {
            Log.w(TAG, "清理冷启动遗留提醒通知失败: ${err.message}")
        }
    }

    override fun onNewIntent(intent: Intent) {
        val isTap = captureNotificationIntent(intent)
        val previousIntent = this.intent
        if (!meshPluginsReady) {
            if (isTap) {
                if (previousIntent !== intent) {
                    clearNotificationExtras(previousIntent)
                }
                if (meshPendingNotifyIntent !== intent) {
                    clearNotificationExtras(meshPendingNotifyIntent)
                }
                // 插件尚未完成 load()：onWebViewCreate 前仅在已有暂存意图时覆盖，之后到达的点击暂存单槽补派。
                meshPendingNotifyIntent = if (meshWebViewCreated || meshPendingNotifyIntent != null) Intent(intent) else null
            } else if (!meshWebViewCreated && meshPendingNotifyIntent == null && previousIntent !== intent) {
                // 非 tap 新 intent（如保活条/桌面图标）到达时，保留尚未消费的启动通知点击。
                val prevId = extractTapNotifyId(previousIntent)
                if (prevId != null) {
                    meshPendingNotifyIntent = buildSyntheticTapIntent(prevId)
                    clearNotificationExtras(previousIntent)
                }
            }
            setIntent(intent)
            return
        }
        if (isTap && previousIntent !== intent) {
            clearNotificationExtras(previousIntent)
        }
        setIntent(intent)
        super.onNewIntent(intent)
        if (isTap) {
            clearNotificationExtras(intent)
        }
    }

    private fun removeBridgeListener(target: WebView?) {
        if (target != null && WebViewFeature.isFeatureSupported(WebViewFeature.WEB_MESSAGE_LISTENER)) {
            try {
                WebViewCompat.removeWebMessageListener(target, "MeshAndroidBridge")
            } catch (_: Exception) {
                // WebView 正在销毁或监听未绑定时安全忽略
            }
        }
    }

    private fun cancelPendingBackTimeout() {
        meshPendingBackTimeout?.let { meshMainHandler.removeCallbacks(it) }
        meshPendingBackTimeout = null
    }

    private fun wrapWebViewClients(webView: WebView) {
        val origClient = if (WebViewFeature.isFeatureSupported(WebViewFeature.GET_WEB_VIEW_CLIENT)) {
            try { WebViewCompat.getWebViewClient(webView) } catch (_: Exception) { null }
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            webView.webViewClient
        } else {
            null
        }
        if (origClient != null && origClient !is MeshWebViewClient) {
            webView.webViewClient = MeshWebViewClient(origClient) { deadView ->
                handleRendererProcessGone(deadView)
            }
        }
        val origChrome = if (WebViewFeature.isFeatureSupported(WebViewFeature.GET_WEB_CHROME_CLIENT)) {
            try { WebViewCompat.getWebChromeClient(webView) } catch (_: Exception) { null }
        } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            webView.webChromeClient
        } else {
            null
        }
        if (origChrome != null && origChrome !is MeshWebChromeClient) {
            val host = meshHost ?: return
            val wrapped = MeshWebChromeClient(origChrome, this, host)
            meshWebChromeClient = wrapped
            webView.webChromeClient = wrapped
        }
    }

    private val recoverRenderer = Runnable {
        if (meshRendererRecoveryScheduled && meshWebView == null && !isFinishing && !isDestroyed) {
            recreate()
        }
    }

    private fun handleRendererProcessGone(deadView: WebView) {
        if (meshWebView !== deadView || meshRendererRecoveryScheduled) return
        meshRendererRecoveryScheduled = true
        val now = SystemClock.elapsedRealtime()
        rendererFailures = if (now - meshLastRendererCrashAtMs >= RENDERER_CRASH_WINDOW_MS) 1 else rendererFailures + 1
        meshLastRendererCrashAtMs = now
        Log.w(TAG, "网页渲染进程已退出，连续第 $rendererFailures 次")
        meshMainHandler.post {
            if (meshWebView !== deadView || isFinishing || isDestroyed) return@post
            cancelPendingBackTimeout()
            meshWebChromeClient?.cancelPending()
            meshWebChromeClient = null
            removeBridgeListener(deadView)
            if (meshWebView === deadView) {
                meshWebView = null
            }
            meshBackCallback?.remove()
            meshBackCallback = null
            val oldDispatcher = meshBridgeDispatcher
            val oldUpdater = meshUpdater
            val oldHost = meshHost
            meshBridgeDispatcher = null
            meshUpdater = null
            meshHost = null
            oldDispatcher?.destroy()
            oldUpdater?.destroy()
            oldHost?.destroy()
            try {
                (deadView.parent as? ViewGroup)?.removeView(deadView)
                deadView.destroy()
            } catch (_: Exception) {
                // 渲染进程已崩溃，忽略销毁过程中的异常
            }
            if (rendererFailures <= MAX_RENDERER_RETRIES) {
                meshMainHandler.postDelayed(recoverRenderer, if (rendererFailures == 1) 0L else 1_000L)
            } else {
                val retry = Button(this).apply {
                    text = "重新加载"
                    setOnClickListener {
                        isEnabled = false
                        rendererFailures = 0
                        recreate()
                    }
                }
                setContentView(android.widget.FrameLayout(this).apply {
                    addView(retry, android.widget.FrameLayout.LayoutParams(-2, -2, android.view.Gravity.CENTER))
                })
            }
        }
    }

    override fun onWebViewCreate(webView: WebView) {
        removeBridgeListener(meshWebView)
        if (meshWebView !== webView) {
            removeBridgeListener(webView)
        }
        cancelPendingBackTimeout()
        meshWebChromeClient?.cancelPending()
        meshWebChromeClient = null
        meshBackCallback?.remove()
        meshBackCallback = null
        meshBridgeDispatcher?.destroy()
        meshUpdater?.destroy()
        meshHost?.destroy()
        meshMainHandler.removeCallbacks(recoverRenderer)
        meshRendererRecoveryScheduled = false
        meshWebView = webView
        meshWebViewCreated = true
        applyRendererPriority(webView, WebView.RENDERER_PRIORITY_IMPORTANT)
        val updater = ApkUpdater(this, webView)
        val host = AndroidHostBridge(this, webView)
        val dispatcher = AndroidBridgeDispatcher(webView, host, updater)
        meshUpdater = updater
        meshHost = host
        meshBridgeDispatcher = dispatcher
        // Android 11+ 重建 Activity 返回未知来源设置页时 onResume 可能先于 onWebViewCreate 触发，需补调一次恢复安装。
        if (lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED)) {
            updater.onHostResume()
        }
        // 仅经源锁定 WebMessageListener 暴露单通道原生桥；不支持时 fail-closed，绝不降级回全局对象注入。
        if (WebViewFeature.isFeatureSupported(WebViewFeature.WEB_MESSAGE_LISTENER)) {
            val allowedOrigins = mutableSetOf("http://tauri.localhost", "https://tauri.localhost")
            if (BuildConfig.DEBUG) {
                allowedOrigins.add("http://localhost:1420")
                allowedOrigins.add("http://127.0.0.1:1420")
            }
            WebViewCompat.addWebMessageListener(
                webView,
                "MeshAndroidBridge",
                allowedOrigins,
            ) { _, message, _, isMainFrame, replyProxy ->
                if (!isMainFrame) return@addWebMessageListener
                val payload = try {
                    message.data
                } catch (_: IllegalStateException) {
                    null
                }
                dispatcher.handleMessage(payload, replyProxy)
            }
        }
        val launchIntent = intent
        val launchTapId = if (captureNotificationIntent(launchIntent)) extractTapNotifyId(launchIntent) else null
        val hasLaunchTap = launchTapId != null
        super.onWebViewCreate(webView)
        // Wry 仅在首次进程启动 setWebView 后同步执行 NotificationPlugin.load(webView)；
        // 进程保活期间重建 Activity 时 PluginManager 单例不会再次 load，需补派 launchIntent 后再清理 extra。
        webView.post {
            val wasPluginLoaded = meshPluginLoadedOnce
            meshPluginLoadedOnce = true
            if (isFinishing || isDestroyed) return@post
            if (meshWebView === webView) {
                wrapWebViewClients(webView)
            }
            meshPluginsReady = true
            val deferred = meshPendingNotifyIntent
            meshPendingNotifyIntent = null
            val deferredTapId = if (captureNotificationIntent(deferred)) extractTapNotifyId(deferred) else null
            if (deferred != null && deferredTapId != null) {
                if (hasLaunchTap && launchIntent !== deferred) {
                    clearNotificationExtras(launchIntent)
                }
                if (wasPluginLoaded || !hasLaunchTap || deferredTapId != launchTapId) {
                    setIntent(deferred)
                    super.onNewIntent(deferred)
                }
                clearNotificationExtras(deferred)
            } else if (hasLaunchTap && launchIntent != null) {
                if (wasPluginLoaded) {
                    setIntent(launchIntent)
                    super.onNewIntent(launchIntent)
                }
                clearNotificationExtras(launchIntent)
            }
        }
        fitPageToVisibleArea()
        host.ensureNotificationPermission()
        host.startNetworkMonitor()
        val backCallback = object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                val settled = AtomicBoolean(false)
                val timeoutTask = Runnable {
                    if (settled.compareAndSet(false, true) && !isFinishing && !isDestroyed && meshWebView === webView) {
                        moveTaskToBack(true)
                    }
                }
                cancelPendingBackTimeout()
                meshPendingBackTimeout = timeoutTask
                meshMainHandler.postDelayed(timeoutTask, BACK_PRESS_TIMEOUT_MS)
                webView.evaluateJavascript(
                    "(function(){try{return Boolean(window.__meshHandleBack&&window.__meshHandleBack())}catch(e){return false}})()",
                ) { result ->
                    meshMainHandler.removeCallbacks(timeoutTask)
                    if (meshPendingBackTimeout === timeoutTask) {
                        meshPendingBackTimeout = null
                    }
                    if (!settled.compareAndSet(false, true)) return@evaluateJavascript
                    if (isFinishing || isDestroyed || meshWebView !== webView) return@evaluateJavascript
                    if (result?.trim() != "true") {
                        moveTaskToBack(true)
                    }
                }
            }
        }
        meshBackCallback = backCallback
        onBackPressedDispatcher.addCallback(this, backCallback)
    }

    // 仅放行本应用告警 ID 段（>= FIRST_ALERT_NOTIFICATION_ID）的 tap 通知意图，并强制覆写 LocalNotficationObject 仅留整数 ID；
    // 其余分支一律剥离全部通知 extra，防止导出 Activity 的外部 Intent 注入伪造 JSON 或撤回保活条/任意通知。
    private fun captureNotificationIntent(candidate: Intent?): Boolean {
        if (candidate == null) return false
        val notifId = extractTapNotifyId(candidate)
        if (notifId == null) {
            clearNotificationExtras(candidate)
            return false
        }
        return try {
            candidate.putExtra(NOTIF_OBJ_EXTRA, "{\"id\":$notifId}")
            true
        } catch (_: Exception) {
            clearNotificationExtras(candidate)
            false
        }
    }

    private fun clearNotificationExtras(candidate: Intent?) {
        if (candidate == null) return
        try {
            candidate.removeExtra(NOTIF_ID_EXTRA)
            candidate.removeExtra(NOTIF_OBJ_EXTRA)
            candidate.removeExtra(NOTIF_ACTION_EXTRA)
            candidate.removeExtra(NOTIF_REPEAT_EXTRA)
            candidate.removeExtra(NOTIF_REMOTE_INPUT_EXTRA)
        } catch (_: Exception) {
            // 外部恶意 Intent 携带损坏 Parcelable 时直接丢弃整个 extras Bundle
            candidate.replaceExtras(null as Bundle?)
        }
    }

    // 统一在原生内容容器扣掉状态栏、挖孔区、底部导航栏与软键盘高度，避免顶部重叠及 Android 15 软键盘顶飞标题栏。
    private fun fitPageToVisibleArea() {
        val content = findViewById<ViewGroup>(android.R.id.content) ?: return
        ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
            val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
            view.setPadding(bars.left, bars.top, bars.right, maxOf(bars.bottom, ime.bottom))
            WindowInsetsCompat.CONSUMED
        }
        ViewCompat.requestApplyInsets(content)
    }

    // 切入后台时保持 WebView 渲染进程与前台保活服务同级绑定，避免系统瞬间降权回收导致切回白屏。
    private fun applyRendererPriority(webView: WebView?, priority: Int) {
        if (webView == null || Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        try {
            webView.setRendererPriorityPolicy(priority, false)
        } catch (_: Exception) {
            // 忽略个别定制系统 WebView 实现差异
        }
    }

    override fun onPause() {
        KeepAliveService.setForeground(false)
        applyRendererPriority(meshWebView, WebView.RENDERER_PRIORITY_BOUND)
        super.onPause()
    }

    override fun onResume() {
        super.onResume()
        KeepAliveService.setForeground(true)
        applyRendererPriority(meshWebView, WebView.RENDERER_PRIORITY_IMPORTANT)
        val webView = meshWebView
        webView?.post {
            if (!isFinishing && !isDestroyed && meshWebView === webView) {
                webView.invalidate()
                webView.requestLayout()
            }
        }
        meshUpdater?.onHostResume()
        KeepAliveService.refreshNotification(this)
        webView?.evaluateJavascript(
            "(function(){try{window.dispatchEvent(new Event('mesh-host-resume'))}catch(e){}})()",
            null,
        )
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        meshHost?.onRequestPermissionsResult(requestCode, grantResults)
    }

    override fun onDestroy() {
        KeepAliveService.setForeground(false)
        cancelPendingBackTimeout()
        meshWebChromeClient?.cancelPending()
        meshWebChromeClient = null
        removeBridgeListener(meshWebView)
        meshBackCallback?.remove()
        meshBackCallback = null
        meshBridgeDispatcher?.destroy()
        meshUpdater?.destroy()
        meshHost?.destroy()
        meshBridgeDispatcher = null
        meshUpdater = null
        meshHost = null
        meshWebView = null
        meshWebViewCreated = false
        meshPluginsReady = false
        meshPendingNotifyIntent = null
        meshMainHandler.removeCallbacks(recoverRenderer)
        meshRendererRecoveryScheduled = false
        super.onDestroy()
    }
}

/** 代理包裹 Wry `RustWebViewClient`：完整转发原有回调，并接管 `onRenderProcessGone` 阻止宿主进程被系统强杀。 */
private class MeshWebViewClient(
    private val delegate: WebViewClient,
    private val onRendererGone: (WebView) -> Unit,
) : WebViewClient() {
    override fun onRenderProcessGone(view: WebView?, detail: RenderProcessGoneDetail?): Boolean {
        if (view != null) onRendererGone(view)
        return true
    }

    override fun shouldOverrideUrlLoading(view: WebView?, request: WebResourceRequest?): Boolean =
        if (view == null || request == null) false else delegate.shouldOverrideUrlLoading(view, request)

    @Deprecated("Deprecated in Java")
    override fun shouldOverrideUrlLoading(view: WebView?, url: String?): Boolean =
        if (view == null || url == null) false else delegate.shouldOverrideUrlLoading(view, url)

    override fun shouldInterceptRequest(view: WebView?, request: WebResourceRequest?): WebResourceResponse? =
        if (view == null || request == null) null else delegate.shouldInterceptRequest(view, request)

    @Deprecated("Deprecated in Java")
    override fun shouldInterceptRequest(view: WebView?, url: String?): WebResourceResponse? =
        if (view == null || url == null) null else delegate.shouldInterceptRequest(view, url)

    override fun onPageStarted(view: WebView?, url: String?, favicon: Bitmap?) {
        if (view != null && url != null) delegate.onPageStarted(view, url, favicon)
    }

    override fun onPageFinished(view: WebView?, url: String?) {
        if (view != null && url != null) delegate.onPageFinished(view, url)
    }

    override fun doUpdateVisitedHistory(view: WebView?, url: String?, isReload: Boolean) {
        if (view != null && url != null) delegate.doUpdateVisitedHistory(view, url, isReload)
    }

    override fun onReceivedError(view: WebView?, request: WebResourceRequest?, error: WebResourceError?) {
        if (view != null && request != null && error != null) delegate.onReceivedError(view, request, error)
    }

    @Deprecated("Deprecated in Java")
    override fun onReceivedError(view: WebView?, errorCode: Int, description: String?, failingUrl: String?) {
        if (view != null) delegate.onReceivedError(view, errorCode, description, failingUrl)
    }

    override fun onReceivedHttpError(view: WebView?, request: WebResourceRequest?, errorResponse: WebResourceResponse?) {
        if (view != null && request != null && errorResponse != null) {
            delegate.onReceivedHttpError(view, request, errorResponse)
        }
    }

    override fun onReceivedSslError(view: WebView?, handler: SslErrorHandler?, error: SslError?) {
        if (view != null && handler != null && error != null) delegate.onReceivedSslError(view, handler, error)
    }

    override fun onReceivedHttpAuthRequest(view: WebView?, handler: HttpAuthHandler?, host: String?, realm: String?) {
        if (view != null && handler != null) delegate.onReceivedHttpAuthRequest(view, handler, host, realm)
    }

    override fun onReceivedClientCertRequest(view: WebView?, request: ClientCertRequest?) {
        if (view != null && request != null) delegate.onReceivedClientCertRequest(view, request)
    }

    override fun onReceivedLoginRequest(view: WebView?, realm: String?, account: String?, args: String?) {
        if (view != null) delegate.onReceivedLoginRequest(view, realm, account, args)
    }

    override fun onFormResubmission(view: WebView?, dontResend: Message?, resend: Message?) {
        if (view != null) delegate.onFormResubmission(view, dontResend, resend)
    }

    override fun onLoadResource(view: WebView?, url: String?) {
        if (view != null) delegate.onLoadResource(view, url)
    }

    override fun onPageCommitVisible(view: WebView?, url: String?) {
        if (view != null) delegate.onPageCommitVisible(view, url)
    }

    override fun onScaleChanged(view: WebView?, oldScale: Float, newScale: Float) {
        if (view != null) delegate.onScaleChanged(view, oldScale, newScale)
    }

    override fun shouldOverrideKeyEvent(view: WebView?, event: KeyEvent?): Boolean =
        if (view == null || event == null) false else delegate.shouldOverrideKeyEvent(view, event)

    override fun onUnhandledKeyEvent(view: WebView?, event: KeyEvent?) {
        if (view != null) delegate.onUnhandledKeyEvent(view, event)
    }

    override fun onSafeBrowsingHit(
        view: WebView?,
        request: WebResourceRequest?,
        threatType: Int,
        callback: SafeBrowsingResponse?,
    ) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1 && view != null && request != null && callback != null) {
            delegate.onSafeBrowsingHit(view, request, threatType, callback)
        }
    }
}
