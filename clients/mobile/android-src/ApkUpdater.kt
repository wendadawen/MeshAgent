package dev.meshagent.mobile

import android.app.Activity
import android.content.Intent
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Looper
import android.provider.Settings
import android.util.Log
import android.webkit.WebView
import android.widget.Toast
import androidx.core.content.FileProvider
import java.io.File
import java.security.MessageDigest
import java.util.Locale
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * Android 极简本地 APK 安装器：
 * 更新清单拉取、minisign 验签、版本比较、镜像路由与 SHA-256 下载均已统一收口到 Rust `mesh-updater`；
 * 本类只保留：1）限定路径在缓存 updates 目录；2）核验包名与签名证书指纹与当前已装应用一致；3）申请未知来源权限并拉起系统安装器。
 */
class ApkUpdater(
    private val activity: Activity,
    private val webView: WebView,
) {
    companion object {
        private const val TAG = "MeshApkUpdater"
        private const val UPDATES_CACHE_DIR = "updates"
    }

    private val prefs by lazy {
        activity.getSharedPreferences("mesh_apk_updater", Activity.MODE_PRIVATE)
    }

    private val worker = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "mesh-apk-updater").apply { isDaemon = true }
    }

    @Volatile
    private var destroyed = false

    private fun savePendingApk(path: String?) {
        prefs.edit().apply {
            if (path.isNullOrEmpty()) remove("pending_apk_path") else putString("pending_apk_path", path)
        }.apply()
    }

    private fun loadPendingApk(): String? = prefs.getString("pending_apk_path", null)

    fun installLocalApk(filePath: String?): String {
        val raw = filePath?.trim().orEmpty()
        if (raw.isEmpty()) return "安装包路径为空"
        val apk = try {
            resolveAllowedApk(raw)
        } catch (err: Exception) {
            return err.message ?: "安装包路径非法"
        }
        val verifyErr = verifyApkIdentity(apk)
        if (verifyErr != null) {
            apk.delete()
            return verifyErr
        }
        if (!canInstallPackages()) {
            if (!openUnknownSourcesSettings()) {
                savePendingApk(null)
                return "无法打开系统「安装未知应用」权限设置页，请在系统设置中手动开启后重试"
            }
            savePendingApk(apk.path)
            return "permission:请在系统设置中允许 MeshAgent 安装应用，授权后返回将自动继续"
        }
        savePendingApk(null)
        return launchSystemInstaller(apk)
    }

    fun onHostResume() {
        if (destroyed) return
        val pending = loadPendingApk() ?: return
        // 无论是否已授权，回到前台后立即消费并清理 pending_apk_path，避免未授权返回后下次意外重触发。
        savePendingApk(null)
        if (!canInstallPackages()) {
            reportResumeError("未授予安装未知应用权限，已取消自动继续安装")
            return
        }
        try {
            worker.execute {
                if (destroyed) return@execute
                val apk = try {
                    resolveAllowedApk(pending)
                } catch (err: Exception) {
                    reportResumeError(err.message ?: "待安装的更新包已失效，请重新下载")
                    return@execute
                }
                val verifyErr = verifyApkIdentity(apk)
                if (verifyErr != null) {
                    apk.delete()
                    reportResumeError(verifyErr)
                    return@execute
                }
                if (destroyed) return@execute
                val launchErr = launchSystemInstaller(apk)
                if (launchErr.isNotEmpty()) {
                    reportResumeError(launchErr)
                }
            }
        } catch (err: RejectedExecutionException) {
            Log.w(TAG, "恢复 APK 安装任务提交失败：执行器已关闭", err)
        }
    }

    fun destroy() {
        destroyed = true
        worker.shutdownNow()
    }

    private fun reportResumeError(message: String) {
        Log.w(TAG, "恢复安装 APK 失败：$message")
        if (destroyed || activity.isFinishing || activity.isDestroyed) return
        webView.post {
            if (destroyed || activity.isFinishing || activity.isDestroyed) return@post
            Toast.makeText(activity, message, Toast.LENGTH_LONG).show()
        }
    }

    private fun resolveAllowedApk(rawPath: String): File {
        val allowedDir = File(activity.cacheDir, UPDATES_CACHE_DIR).canonicalFile
        val target = File(rawPath).canonicalFile
        val prefix = allowedDir.path + File.separator
        if (!target.path.startsWith(prefix)
            || !target.name.lowercase(Locale.ROOT).endsWith(".apk")
            || !target.isFile
        ) {
            throw SecurityException("拒绝安装非受控缓存目录中的安装包")
        }
        return target
    }

    /** 核验待安装 APK 的包名与签名证书 SHA-256 与当前已安装应用完全一致，防止签名不匹配或篡改包。 */
    private fun verifyApkIdentity(apk: File): String? {
        val pm = activity.packageManager
        val archiveInfo = readArchivePackageInfo(pm, apk.path)
            ?: return "无法解析 APK 包信息，安装包可能已损坏"
        if (archiveInfo.packageName != activity.packageName) {
            return "安装包应用标识不匹配（预期 ${activity.packageName}）"
        }
        val installedInfo = readInstalledPackageInfo(pm, activity.packageName)
            ?: return "无法读取当前应用签名信息"
        val installedCerts = extractCertSha256(installedInfo)
        val archiveCerts = extractCertSha256(archiveInfo)
        if (installedCerts.isEmpty() || archiveCerts.isEmpty() || installedCerts != archiveCerts) {
            return "安装包签名证书与当前应用不一致，已拒绝安装"
        }
        return null
    }

    @Suppress("DEPRECATION")
    private fun readArchivePackageInfo(pm: PackageManager, apkPath: String): PackageInfo? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            pm.getPackageArchiveInfo(apkPath, PackageManager.GET_SIGNING_CERTIFICATES)
        } else {
            pm.getPackageArchiveInfo(apkPath, PackageManager.GET_SIGNATURES)
        }

    @Suppress("DEPRECATION")
    private fun readInstalledPackageInfo(pm: PackageManager, pkg: String): PackageInfo? =
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
                pm.getPackageInfo(pkg, PackageManager.GET_SIGNING_CERTIFICATES)
            } else {
                pm.getPackageInfo(pkg, PackageManager.GET_SIGNATURES)
            }
        } catch (_: Exception) {
            null
        }

    @Suppress("DEPRECATION")
    private fun extractCertSha256(info: PackageInfo): Set<String> {
        val sigs = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            val signingInfo = info.signingInfo
            if (signingInfo == null) {
                emptyArray()
            } else if (signingInfo.hasMultipleSigners()) {
                signingInfo.apkContentsSigners ?: emptyArray()
            } else {
                signingInfo.signingCertificateHistory ?: emptyArray()
            }
        } else {
            info.signatures ?: emptyArray()
        }
        val md = MessageDigest.getInstance("SHA-256")
        return sigs.map { sig ->
            md.reset()
            md.digest(sig.toByteArray()).joinToString("") { "%02x".format(it) }
        }.toSet()
    }

    private fun launchSystemInstaller(apk: File): String {
        if (destroyed) return "页面已关闭"
        val error = AtomicReference("")
        val latch = CountDownLatch(1)
        activity.runOnUiThread {
            try {
                if (destroyed || activity.isFinishing || activity.isDestroyed) {
                    error.set("页面已关闭")
                    return@runOnUiThread
                }
                val authority = "${activity.packageName}.apkupdate.fileprovider"
                val uri = FileProvider.getUriForFile(activity, authority, apk)
                val intent = Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(uri, "application/vnd.android.package-archive")
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                activity.startActivity(intent)
            } catch (err: Exception) {
                error.set("无法调起系统安装器：${err.message ?: "未知错误"}")
            } finally {
                latch.countDown()
            }
        }
        val completed = try {
            latch.await(5, TimeUnit.SECONDS)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            false
        }
        return if (completed) error.get() else "调起系统安装器超时"
    }

    private fun canInstallPackages(): Boolean =
        Build.VERSION.SDK_INT < Build.VERSION_CODES.O || activity.packageManager.canRequestPackageInstalls()

    private fun openUnknownSourcesSettings(): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return true
        if (destroyed || activity.isFinishing || activity.isDestroyed) return false
        val opened = AtomicBoolean(false)
        val open = {
            if (!destroyed && !activity.isFinishing && !activity.isDestroyed) {
                val intent = Intent(
                    Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                    Uri.parse("package:${activity.packageName}"),
                )
                try {
                    activity.startActivity(intent)
                    opened.set(true)
                } catch (err: Exception) {
                    Log.w(TAG, "无法打开安装未知应用权限设置页: ${err.message}", err)
                }
            }
        }
        if (Looper.myLooper() == Looper.getMainLooper()) {
            open()
            return opened.get()
        }
        val latch = CountDownLatch(1)
        activity.runOnUiThread {
            try {
                open()
            } finally {
                latch.countDown()
            }
        }
        return try {
            latch.await(5, TimeUnit.SECONDS) && opened.get()
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
            false
        }
    }
}
