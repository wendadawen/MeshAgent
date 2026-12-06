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
        private const val CHANNEL_ID = "meshagent_keepalive"
        private const val NOTIFICATION_ID = 41001
        private const val EXTRA_TITLE = "title"
        private const val EXTRA_TEXT = "text"

        private val mainHandler = Handler(Looper.getMainLooper())
        @Volatile private var desiredRunning = false
        @Volatile private var running = false
        @Volatile private var latestTitle = "MeshAgent"
        @Volatile private var latestText = "已保持后台连接"

        fun startOrUpdate(context: Context, title: String, text: String) {
            val appCtx = context.applicationContext
            val cleanTitle = title.ifBlank { "MeshAgent" }
            val cleanText = text.ifBlank { "已保持后台连接" }
            mainHandler.post {
                desiredRunning = true
                latestTitle = cleanTitle
                latestText = cleanText
                if (running) {
                    updateNotification(appCtx, cleanTitle, cleanText)
                    return@post
                }
                val intent = Intent(appCtx, KeepAliveService::class.java).apply {
                    putExtra(EXTRA_TITLE, cleanTitle)
                    putExtra(EXTRA_TEXT, cleanText)
                }
                try {
                    ContextCompat.startForegroundService(appCtx, intent)
                } catch (_: Exception) {
                    // Android 12+ 后台冷启动受限时保留 desiredRunning，回到前台由 refreshNotification 自动补拉
                }
            }
        }

        fun refreshNotification(context: Context) {
            val appCtx = context.applicationContext
            mainHandler.post {
                if (running) {
                    updateNotification(appCtx, latestTitle, latestText)
                } else if (desiredRunning) {
                    startOrUpdate(appCtx, latestTitle, latestText)
                }
            }
        }

        fun stop(context: Context) {
            val appCtx = context.applicationContext
            mainHandler.post {
                desiredRunning = false
                running = false
                try {
                    appCtx.stopService(Intent(appCtx, KeepAliveService::class.java))
                } catch (_: Exception) {
                    // 忽略已停止异常
                }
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
            running = false
            stopSelf()
            return START_NOT_STICKY
        }
        val title = intent.getStringExtra(EXTRA_TITLE)?.takeIf { it.isNotBlank() } ?: latestTitle
        val text = intent.getStringExtra(EXTRA_TEXT)?.takeIf { it.isNotBlank() } ?: latestText
        latestTitle = title
        latestText = text
        val fgsType = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING
        } else {
            0
        }
        try {
            ServiceCompat.startForeground(this, NOTIFICATION_ID, buildNotification(this, title, text), fgsType)
            if (!desiredRunning) {
                running = false
                ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
                stopSelf()
                return START_NOT_STICKY
            }
            running = true
        } catch (_: Exception) {
            running = false
            stopSelf()
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        running = false
        super.onDestroy()
    }
}
