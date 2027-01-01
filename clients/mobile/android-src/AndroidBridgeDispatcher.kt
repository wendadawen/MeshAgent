package dev.meshagent.mobile

import android.os.Looper
import android.util.Log
import android.webkit.WebView
import androidx.webkit.JavaScriptReplyProxy
import org.json.JSONObject
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException

/**
 * Android WebMessage 单通道桥接分发器：
 * 仅接受主帧受信任 origin 经 `WebViewCompat.addWebMessageListener` 发来的 `{ id, method, args }`，
 * 轻量 UI 操作直接在主线程执行，文件保存与 APK 校验安装放入守护工作线程，所有异常均兜底回传错误。
 */
class AndroidBridgeDispatcher(
    private val webView: WebView,
    private val host: AndroidHostBridge,
    private val updater: ApkUpdater,
) {
    companion object {
        private const val TAG = "MeshAndroidBridge"
    }

    private val ioExecutor = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "mesh-bridge-io").apply { isDaemon = true }
    }

    @Volatile
    private var destroyed = false

    fun handleMessage(rawPayload: String?, replyProxy: JavaScriptReplyProxy) {
        if (destroyed || rawPayload.isNullOrBlank()) return
        val req = try {
            JSONObject(rawPayload)
        } catch (err: Exception) {
            Log.w(TAG, "忽略非法桥接 JSON 消息: ${err.message}")
            return
        }
        val id = req.optLong("id", 0L)
        val method = req.optString("method", "").trim()
        val args = req.optJSONObject("args")
        if (method.isEmpty()) {
            replyError(id, replyProxy, "缺少桥接方法名")
            return
        }
        when (method) {
            "requestCameraPermission" -> runSync(id, replyProxy) {
                host.requestCameraPermission()
                true
            }
            "startKeepAlive" -> runSync(id, replyProxy) {
                host.startKeepAlive(optStringOrNull(args, "title"), optStringOrNull(args, "text"))
                true
            }
            "stopKeepAlive" -> runSync(id, replyProxy) {
                host.stopKeepAlive()
                true
            }
            "deviceModel" -> runSync(id, replyProxy) { host.deviceModel() }
            "notificationsEnabled" -> runSync(id, replyProxy) { host.notificationsEnabled() }
            "openNotificationSettings" -> runSync(id, replyProxy) {
                host.openNotificationSettings()
                true
            }
            "isIgnoringBatteryOptimizations" -> runSync(id, replyProxy) {
                host.isIgnoringBatteryOptimizations()
            }
            "requestIgnoreBatteryOptimizations" -> runSync(id, replyProxy) {
                host.requestIgnoreBatteryOptimizations()
            }
            "openExternal" -> runSync(id, replyProxy) {
                host.openExternal(optStringOrNull(args, "url"))
            }
            "copyText" -> runSync(id, replyProxy) {
                host.copyText(optStringOrNull(args, "text"))
            }
            "setSystemTheme" -> runSync(id, replyProxy) {
                host.setSystemTheme(args?.optBoolean("dark", false) == true)
                true
            }
            "abortAllSaveFiles" -> runSync(id, replyProxy) {
                host.abortAllSaveFiles()
                true
            }
            "beginSaveFile" -> {
                // 在入队 ioExecutor 前同步捕获世代号，防止重载触发的 abortAllSaveFiles 超车后仍泄漏新槽位。
                val expectedEpoch = host.currentSavesGeneration()
                val fileName = optStringOrNull(args, "fileName")
                val mimeType = optStringOrNull(args, "mimeType")
                runAsync(id, replyProxy) {
                    host.beginSaveFile(fileName, mimeType, expectedEpoch)
                }
            }
            "writeSaveFileChunk" -> runAsync(id, replyProxy) {
                host.writeSaveFileChunk(
                    optStringOrNull(args, "token"),
                    optStringOrNull(args, "base64Chunk"),
                )
            }
            "finishSaveFile" -> runAsync(id, replyProxy) {
                host.finishSaveFile(optStringOrNull(args, "token"))
            }
            "abortSaveFile" -> runAsync(id, replyProxy) {
                host.abortSaveFile(optStringOrNull(args, "token"))
                true
            }
            "installLocalApk" -> runAsync(id, replyProxy) {
                updater.installLocalApk(optStringOrNull(args, "filePath"))
            }
            else -> replyError(id, replyProxy, "不支持的桥接方法：$method")
        }
    }

    fun destroy() {
        destroyed = true
        ioExecutor.shutdownNow()
    }

    private fun runSync(id: Long, replyProxy: JavaScriptReplyProxy, action: () -> Any?) {
        try {
            val result = action()
            replyOk(id, replyProxy, result)
        } catch (err: Exception) {
            Log.w(TAG, "桥接方法执行异常: ${err.message}", err)
            replyError(id, replyProxy, err.message ?: "桥接调用失败")
        }
    }

    private fun runAsync(id: Long, replyProxy: JavaScriptReplyProxy, action: () -> Any?) {
        if (destroyed) {
            replyError(id, replyProxy, "页面已关闭")
            return
        }
        try {
            ioExecutor.execute {
                if (destroyed) {
                    replyError(id, replyProxy, "页面已关闭")
                    return@execute
                }
                try {
                    val result = action()
                    replyOk(id, replyProxy, result)
                } catch (err: Exception) {
                    Log.w(TAG, "后台桥接方法执行异常: ${err.message}", err)
                    replyError(id, replyProxy, err.message ?: "桥接调用失败")
                }
            }
        } catch (_: RejectedExecutionException) {
            replyError(id, replyProxy, "页面已关闭")
        }
    }

    private fun replyOk(id: Long, replyProxy: JavaScriptReplyProxy, value: Any?) {
        if (id <= 0L) return
        val payload = JSONObject().apply {
            put("id", id)
            put("ok", true)
            put("value", value ?: JSONObject.NULL)
        }.toString()
        sendReply(replyProxy, payload)
    }

    private fun replyError(id: Long, replyProxy: JavaScriptReplyProxy, message: String) {
        if (id <= 0L) return
        val payload = JSONObject().apply {
            put("id", id)
            put("ok", false)
            put("error", message)
        }.toString()
        sendReply(replyProxy, payload)
    }

    private fun sendReply(replyProxy: JavaScriptReplyProxy, payload: String) {
        if (destroyed) return
        if (Looper.myLooper() == Looper.getMainLooper()) {
            try {
                replyProxy.postMessage(payload)
            } catch (err: Exception) {
                Log.w(TAG, "回传桥接结果失败: ${err.message}")
            }
            return
        }
        webView.post {
            if (destroyed) return@post
            try {
                replyProxy.postMessage(payload)
            } catch (err: Exception) {
                Log.w(TAG, "主线程回传桥接结果失败: ${err.message}")
            }
        }
    }

    private fun optStringOrNull(args: JSONObject?, key: String): String? {
        if (args == null || !args.has(key) || args.isNull(key)) return null
        return args.optString(key)
    }
}
