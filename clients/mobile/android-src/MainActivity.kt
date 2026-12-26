package dev.meshagent.mobile

import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.util.Log
import android.view.ViewGroup
import android.webkit.WebView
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
        private val meshStalePurgedOnce = AtomicBoolean(false)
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
        if (meshStalePurgedOnce.compareAndSet(false, true)) {
            purgeStaleAlertNotifications()
        }
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
    }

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

    // 仅放行本应用告警 ID 段（>= FIRST_ALERT_NOTIFICATION_ID）的 tap 通知意图，并强制覆写 LocalNotficationObject 仅留整数 ID；
    // 其余分支一律剥离全部通知 extra，防止导出 Activity 的外部 Intent 注入伪造 JSON 或撤回保活条/任意通知。
    private fun captureNotificationIntent(candidate: Intent?): Boolean {
        if (candidate == null) return false
        val isValidTap = try {
            if (Intent.ACTION_MAIN != candidate.action) {
                false
            } else {
                val notifId = candidate.getIntExtra(NOTIF_ID_EXTRA, Int.MIN_VALUE)
                val action = candidate.getStringExtra(NOTIF_ACTION_EXTRA)
                if (notifId < FIRST_ALERT_NOTIFICATION_ID || action != "tap") {
                    false
                } else {
                    candidate.putExtra(NOTIF_OBJ_EXTRA, "{\"id\":$notifId}")
                    true
                }
            }
        } catch (_: Exception) {
            false
        }
        if (!isValidTap) {
            clearNotificationExtras(candidate)
        }
        return isValidTap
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
