package dev.meshagent.mobile

import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.view.ViewGroup
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.lifecycle.Lifecycle
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature

class MainActivity : TauriActivity() {
    companion object {
        private const val NOTIF_ID_EXTRA = "NotificationId"
        private const val NOTIF_OBJ_EXTRA = "LocalNotficationObject"
        private const val NOTIF_ACTION_EXTRA = "NotificationUserAction"
        @Volatile private var meshPluginLoadedOnce = false
    }

    private var meshUpdater: ApkUpdater? = null
    private var meshHost: AndroidHostBridge? = null
    private var meshBridgeDispatcher: AndroidBridgeDispatcher? = null
    private var meshBackCallback: OnBackPressedCallback? = null
    private var meshWebView: WebView? = null
    private var meshWebViewCreated = false
    private var meshPluginsReady = false
    private var meshPendingNotifyIntent: Intent? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
    }

    override fun onNewIntent(intent: Intent) {
        val isTap = captureNotificationIntent(intent)
        setIntent(intent)
        if (!meshPluginsReady) {
            // 插件尚未完成 load()：onWebViewCreate 前由 load() 直接读 activity.intent；之后到达的点击暂存单槽补派。
            if (isTap && meshWebViewCreated) {
                meshPendingNotifyIntent = intent
            }
            return
        }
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

    override fun onWebViewCreate(webView: WebView) {
        removeBridgeListener(meshWebView)
        if (meshWebView !== webView) {
            removeBridgeListener(webView)
        }
        meshBackCallback?.remove()
        meshBackCallback = null
        meshBridgeDispatcher?.destroy()
        meshUpdater?.destroy()
        meshHost?.destroy()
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
        val hasLaunchTap = captureNotificationIntent(launchIntent)
        super.onWebViewCreate(webView)
        // Wry 仅在首次进程启动 setWebView 后同步执行 NotificationPlugin.load(webView)；
        // 进程保活期间重建 Activity 时 PluginManager 单例不会再次 load，需补派 launchIntent 后再清理 extra。
        webView.post {
            val wasPluginLoaded = meshPluginLoadedOnce
            meshPluginLoadedOnce = true
            if (isFinishing || isDestroyed) return@post
            meshPluginsReady = true
            val deferred = meshPendingNotifyIntent
            meshPendingNotifyIntent = null
            if (hasLaunchTap && launchIntent !== deferred) {
                if (wasPluginLoaded && launchIntent != null) {
                    setIntent(launchIntent)
                    super.onNewIntent(launchIntent)
                }
                clearNotificationExtras(launchIntent)
            }
            if (deferred != null && captureNotificationIntent(deferred)) {
                setIntent(deferred)
                super.onNewIntent(deferred)
                clearNotificationExtras(deferred)
            }
        }
        fitPageToVisibleArea()
        host.ensureNotificationPermission()
        host.startNetworkMonitor()
        val backCallback = object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                webView.evaluateJavascript(
                    "(function(){try{return Boolean(window.__meshHandleBack&&window.__meshHandleBack())}catch(e){return false}})()",
                ) { result ->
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

    // 强制覆写 LocalNotficationObject 仅留通知整数 ID，防止导出 Activity 的任意 Intent 注入伪造 extra 或敏感内容。
    private fun captureNotificationIntent(candidate: Intent?): Boolean {
        if (candidate == null || Intent.ACTION_MAIN != candidate.action) return false
        val notifId = candidate.getIntExtra(NOTIF_ID_EXTRA, Int.MIN_VALUE)
        if (notifId == Int.MIN_VALUE) return false
        val action = candidate.getStringExtra(NOTIF_ACTION_EXTRA)
        if (action != null && action != "tap") return false
        candidate.putExtra(NOTIF_OBJ_EXTRA, "{\"id\":$notifId}")
        return true
    }

    private fun clearNotificationExtras(candidate: Intent?) {
        candidate?.removeExtra(NOTIF_ID_EXTRA)
        candidate?.removeExtra(NOTIF_OBJ_EXTRA)
        candidate?.removeExtra(NOTIF_ACTION_EXTRA)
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
        applyRendererPriority(meshWebView, WebView.RENDERER_PRIORITY_BOUND)
        super.onPause()
    }

    override fun onResume() {
        super.onResume()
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
        super.onDestroy()
    }
}
