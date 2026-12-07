package dev.meshagent.mobile

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import android.webkit.JavascriptInterface
import android.webkit.WebView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat

/**
 * Android 宿主权限桥接：向 WebView 暴露相机与通知动态权限申请。
 * 挂载为 `window.MeshAndroidHost`，仅由前端 `bridge/tauri.ts` 调用。
 */
class AndroidHostBridge(
    private val activity: Activity,
    private val webView: WebView,
) {
    companion object {
        private const val REQ_CAMERA = 4101
        private const val REQ_NOTIFICATIONS = 4102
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
        KeepAliveService.startOrUpdate(
            activity,
            title?.trim().orEmpty(),
            text?.trim().orEmpty(),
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
