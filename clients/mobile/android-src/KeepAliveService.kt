package dev.meshagent.mobile

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat

/**
 * Android 前台保活服务：切到后台或息屏时维持 Hub 长连接，确保 Agent 审批与完工通知及时送达。
 */
class KeepAliveService : Service() {
    companion object {
        const val ACTION_START = "dev.meshagent.mobile.action.KEEP_ALIVE_START"
        const val ACTION_STOP = "dev.meshagent.mobile.action.KEEP_ALIVE_STOP"

        private const val CHANNEL_ID = "meshagent_keepalive"
        private const val NOTIFICATION_ID = 41001
        private const val EXTRA_TITLE = "title"
        private const val EXTRA_TEXT = "text"
        private const val EXTRA_GENERATION = "generation"
        private const val DEFAULT_TITLE = "MeshAgent"
        private const val DEFAULT_TEXT = "已保持后台连接"

        private val mainHandler = Handler(Looper.getMainLooper())
        @Volatile private var stateGeneration = 0L
        @Volatile private var desiredRunning = false
        @Volatile private var running = false
        @Volatile private var activeInstance: KeepAliveService? = null
        @Volatile private var latestTitle = DEFAULT_TITLE
        @Volatile private var latestText = DEFAULT_TEXT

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

        fun updateKeepAlive(context: Context, title: String?, text: String?) {
            val cleanText = text?.trim().orEmpty()
            if (cleanText.isEmpty()) {
                stop(context)
                return
            }
            startOrUpdate(context, title.orEmpty(), cleanText)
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
            val intent = Intent(appCtx, KeepAliveService::class.java).apply {
                action = ACTION_START
                putExtra(EXTRA_TITLE, title)
                putExtra(EXTRA_TEXT, text)
                putExtra(EXTRA_GENERATION, generation)
            }
            try {
                ContextCompat.startForegroundService(appCtx, intent)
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
                try {
                    appCtx.stopService(Intent(appCtx, KeepAliveService::class.java))
                } catch (_: Exception) {
                    // 忽略已停止异常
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

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent == null) {
            stopForegroundAndSelf(startId)
            return START_NOT_STICKY
        }
        if (intent.action == ACTION_STOP) {
            ++stateGeneration
            desiredRunning = false
            latestTitle = DEFAULT_TITLE
            latestText = DEFAULT_TEXT
            stopForegroundAndSelf(null)
            return START_NOT_STICKY
        }

        val intentGen = intent.getLongExtra(EXTRA_GENERATION, -1L)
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
