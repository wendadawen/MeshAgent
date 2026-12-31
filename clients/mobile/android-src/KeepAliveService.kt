package dev.meshagent.mobile

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log
import android.webkit.WebView
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import java.io.File
import java.lang.ref.WeakReference
import java.util.concurrent.Executors

/**
 * Android 前台保活服务：切到后台或息屏时维持 Hub 长连接，确保 Agent 审批与完工通知及时送达。
 */
class KeepAliveService : Service() {
    companion object {
        private const val TAG = "MeshKeepAlive"
        const val ACTION_START = "dev.meshagent.mobile.action.KEEP_ALIVE_START"

        private const val CHANNEL_ID = "meshagent_keepalive"
        private const val NOTIFICATION_ID = 41001
        private const val EXTRA_TITLE = "title"
        private const val EXTRA_TEXT = "text"
        private const val EXTRA_GENERATION = "generation"
        private const val DEFAULT_TITLE = "MeshAgent"
        private const val DEFAULT_TEXT = "已保持后台连接"
        // 吸收 Wi-Fi/5G 切换瞬间的 onAvailable + onCapabilitiesChanged 连续抖动，合为单次精准唤醒。
        private const val NETWORK_DEBOUNCE_MS = 600L
        private const val NET_WAKE_SOCK_NAME = "net-wake.sock"
        private const val NET_WAKE_MISSING_RETRY_MS = 500L

        private val mainHandler = Handler(Looper.getMainLooper())
        private val networkWakeExecutor = Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "mesh-net-wake").apply { isDaemon = true }
        }
        @Volatile private var stateGeneration = 0L
        @Volatile private var desiredRunning = false
        @Volatile private var running = false
        // 仅在主线程读写：记录在途 startForegroundService 的代次，防止旧实例 onDestroy 误清更新代次的在途标记。
        private var inFlightGeneration: Long? = null
        @Volatile private var activeInstance: KeepAliveService? = null
        @Volatile private var appContext: Context? = null
        @Volatile private var latestTitle = DEFAULT_TITLE
        @Volatile private var latestText = DEFAULT_TEXT
        @Volatile private var foreground = false
        @Volatile private var attachedWebView: WeakReference<WebView>? = null
        private val pendingNetworkResume = Runnable {
            signalNativeNetworkWake()
        }

        fun setForeground(active: Boolean) {
            foreground = active
        }

        fun rememberAppContext(context: Context) {
            appContext = context.applicationContext
        }

        fun bindWebView(webView: WebView) {
            appContext = webView.context.applicationContext
            attachedWebView = WeakReference(webView)
        }

        fun unbindWebView(webView: WebView) {
            if (attachedWebView?.get() === webView) {
                attachedWebView = null
            }
        }

        /** 网络切换去抖唤醒：优先经私有 Unix 域套接字直达 Rust 连接池（避免前后台双唤醒打断在途握手），再通知前台 WebView 同步会话。 */
        fun notifyNetworkChanged(context: Context? = null) {
            if (context != null) appContext = context.applicationContext
            mainHandler.removeCallbacks(pendingNetworkResume)
            mainHandler.postDelayed(pendingNetworkResume, NETWORK_DEBOUNCE_MS)
        }

        private fun signalNativeNetworkWake(retryIfMissing: Boolean = true) {
            val ctx = appContext ?: return
            networkWakeExecutor.execute {
                // 与 Rust app_data_dir()（Tauri PathPlugin.getDataDir -> dataDir）保持严格一致，避免“清理缓存”删掉唤醒套接字。
                val sockFile = File(ctx.dataDir, NET_WAKE_SOCK_NAME)
                if (!sockFile.exists()) {
                    Log.w(TAG, "原生切网唤醒套接字不存在: ${sockFile.absolutePath}")
                    if (retryIfMissing) {
                        mainHandler.postDelayed(
                            { signalNativeNetworkWake(retryIfMissing = false) },
                            NET_WAKE_MISSING_RETRY_MS,
                        )
                    } else {
                        mainHandler.post { dispatchHostResumeOnMain(nativeWoke = false) }
                    }
                    return@execute
                }
                val woke = try {
                    LocalSocket(LocalSocket.SOCKET_STREAM).use { sock ->
                        sock.connect(
                            LocalSocketAddress(
                                sockFile.absolutePath,
                                LocalSocketAddress.Namespace.FILESYSTEM,
                            ),
                        )
                    }
                    true
                } catch (err: Exception) {
                    Log.w(TAG, "连接原生切网唤醒套接字失败: ${err.message}", err)
                    false
                }
                mainHandler.post { dispatchHostResumeOnMain(nativeWoke = woke) }
            }
        }

        private fun dispatchHostResumeOnMain(nativeWoke: Boolean) {
            // 后台切网已由原生套接字直达 Rust 唤醒连接池时，不向冻结 WebView 积压 JS 回调；回到前台由 onResume 同步。
            if (nativeWoke && !foreground) return
            val webView = attachedWebView?.get() ?: return
            val detail = if (nativeWoke) "{detail:{nativeWoke:true}}" else "{detail:{nativeWoke:false}}"
            try {
                webView.evaluateJavascript(
                    "(function(){try{window.dispatchEvent(new CustomEvent('mesh-host-resume',$detail))}catch(e){}})()",
                    null,
                )
            } catch (_: Exception) {
                // WebView 正在销毁或不可用时安全忽略
            }
        }

        fun startOrUpdate(context: Context, title: String, text: String) {
            val cleanText = text.trim()
            if (cleanText.isEmpty()) {
                stop(context)
                return
            }
            val appCtx = context.applicationContext
            val cleanTitle = title.trim().ifEmpty { DEFAULT_TITLE }
            mainHandler.post {
                val generation = ++stateGeneration
                desiredRunning = true
                latestTitle = cleanTitle
                latestText = cleanText
                if (running && activeInstance != null) {
                    updateNotification(appCtx, cleanTitle, cleanText)
                    return@post
                }
                launchForegroundServiceOnMain(appCtx, cleanTitle, cleanText, generation)
            }
        }

        fun refreshNotification(context: Context) {
            val appCtx = context.applicationContext
            mainHandler.post {
                if (!desiredRunning) {
                    activeInstance?.stopForegroundAndSelf(null)
                    cancelNotification(appCtx)
                    return@post
                }
                if (running && activeInstance != null) {
                    updateNotification(appCtx, latestTitle, latestText)
                } else {
                    val generation = ++stateGeneration
                    launchForegroundServiceOnMain(appCtx, latestTitle, latestText, generation)
                }
            }
        }

        private fun launchForegroundServiceOnMain(
            appCtx: Context,
            title: String,
            text: String,
            generation: Long,
        ) {
            latestTitle = title
            latestText = text
            if (inFlightGeneration != null) {
                return
            }
            val intent = Intent(appCtx, KeepAliveService::class.java).apply {
                action = ACTION_START
                putExtra(EXTRA_TITLE, title)
                putExtra(EXTRA_TEXT, text)
                putExtra(EXTRA_GENERATION, generation)
            }
            try {
                ContextCompat.startForegroundService(appCtx, intent)
                inFlightGeneration = generation
            } catch (_: Exception) {
                // Android 12+ 后台冷启动受限时保留 desiredRunning，回到前台由 refreshNotification 自动补拉
            }
        }

        fun stop(context: Context) {
            val appCtx = context.applicationContext
            mainHandler.post {
                ++stateGeneration
                desiredRunning = false
                running = false
                latestTitle = DEFAULT_TITLE
                latestText = DEFAULT_TEXT
                activeInstance?.stopForegroundAndSelf(null)
                cancelNotification(appCtx)
                if (inFlightGeneration == null) {
                    try {
                        appCtx.stopService(Intent(appCtx, KeepAliveService::class.java))
                    } catch (_: Exception) {
                        // 忽略已停止异常
                    }
                }
            }
        }

        private fun cancelNotification(context: Context) {
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
            try {
                nm.cancel(NOTIFICATION_ID)
            } catch (_: Exception) {
                // 忽略通知清理异常
            }
        }

        private fun updateNotification(context: Context, title: String, text: String) {
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
            ensureChannel(nm)
            try {
                nm.notify(NOTIFICATION_ID, buildNotification(context, title, text))
            } catch (_: Exception) {
                // 未授通知权限时忽略
            }
        }

        private fun ensureChannel(nm: NotificationManager) {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
            if (nm.getNotificationChannel(CHANNEL_ID) != null) return
            val channel = NotificationChannel(
                CHANNEL_ID,
                "后台连接保活",
                NotificationManager.IMPORTANCE_LOW,
            ).apply {
                description = "切到后台时保持与 MeshAgent Hub 的连接"
                setShowBadge(false)
                enableVibration(false)
                setSound(null, null)
            }
            nm.createNotificationChannel(channel)
        }

        private fun buildNotification(context: Context, title: String, text: String): Notification {
            val nm = context.getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager
            if (nm != null) ensureChannel(nm)
            val openIntent = Intent(context, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
            }
            val pending = PendingIntent.getActivity(
                context,
                0,
                openIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            return NotificationCompat.Builder(context, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_stat_meshagent)
                .setContentTitle(title)
                .setContentText(text)
                .setGroup(CHANNEL_ID)
                .setShowWhen(false)
                .setOngoing(true)
                .setSilent(true)
                .setOnlyAlertOnce(true)
                .setPriority(NotificationCompat.PRIORITY_LOW)
                .setCategory(NotificationCompat.CATEGORY_SERVICE)
                .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
                .setContentIntent(pending)
                .build()
        }
    }

    private var networkMonitorHeld = false
    private var instanceGeneration = 0L

    override fun onCreate() {
        super.onCreate()
        instanceGeneration = inFlightGeneration ?: stateGeneration
        if (!networkMonitorHeld) {
            networkMonitorHeld = DefaultNetworkMonitor.acquire(this)
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent == null) {
            val currentInFlight = inFlightGeneration
            if (currentInFlight != null && instanceGeneration >= currentInFlight) {
                inFlightGeneration = null
            }
            stopForegroundAndSelf(startId)
            return START_NOT_STICKY
        }
        val intentGen = intent.getLongExtra(EXTRA_GENERATION, -1L)
        if (intentGen > instanceGeneration) {
            instanceGeneration = intentGen
        }
        val currentInFlight = inFlightGeneration
        if (currentInFlight != null && intentGen >= currentInFlight) {
            inFlightGeneration = null
        }

        val isCurrentIntent = intentGen == -1L || intentGen == stateGeneration
        val title: String
        val text: String
        if (!desiredRunning) {
            // 停机早于启动回调到达时，仅用默认占位文案满足 Android 前台服务契约，随后立即摘除通知并停机。
            title = DEFAULT_TITLE
            text = DEFAULT_TEXT
        } else if (isCurrentIntent) {
            title = intent.getStringExtra(EXTRA_TITLE)?.takeIf { it.isNotBlank() } ?: latestTitle
            text = intent.getStringExtra(EXTRA_TEXT)?.takeIf { it.isNotBlank() } ?: latestText
            latestTitle = title
            latestText = text
        } else {
            // 快速 start -> stop -> start 期间到达的过期 Intent，禁止回写旧主机名。
            title = latestTitle
            text = latestText
        }

        val fgsType = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING
        } else {
            0
        }
        try {
            ServiceCompat.startForeground(
                this,
                NOTIFICATION_ID,
                buildNotification(this, title, text),
                fgsType,
            )
            if (!desiredRunning) {
                stopForegroundAndSelf(startId)
                return START_NOT_STICKY
            }
            activeInstance = this
            running = true
        } catch (_: Exception) {
            stopForegroundAndSelf(startId)
        }
        return START_NOT_STICKY
    }

    private fun stopForegroundAndSelf(startId: Int?) {
        if (activeInstance === this) {
            activeInstance = null
        }
        running = false
        try {
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        } catch (_: Exception) {
            // 尚未进入前台态时忽略
        }
        cancelNotification(applicationContext)
        if (startId != null) {
            stopSelf(startId)
        } else {
            stopSelf()
        }
    }

    override fun onDestroy() {
        // 旧实例销毁时绝不清除更新代次的在途 startForegroundService 标记，防 Android 12+ 误调 stopService 崩溃。
        val currentInFlight = inFlightGeneration
        if (currentInFlight != null && instanceGeneration >= currentInFlight) {
            inFlightGeneration = null
        }
        if (networkMonitorHeld) {
            networkMonitorHeld = false
            DefaultNetworkMonitor.release()
        }
        if (activeInstance === this) {
            activeInstance = null
        }
        running = false
        try {
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        } catch (_: Exception) {
            // 忽略销毁期异常
        }
        if (!desiredRunning) {
            cancelNotification(applicationContext)
        }
        super.onDestroy()
    }
}
