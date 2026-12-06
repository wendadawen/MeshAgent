package dev.meshagent.mobile

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import android.webkit.JavascriptInterface
import android.webkit.WebView
import androidx.core.content.FileProvider
import org.json.JSONArray
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.security.MessageDigest
import java.util.Locale
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicBoolean

private data class AndroidReleaseManifest(
    val version: String,
    val url: String,
    val sha256: String,
    val size: Long,
)

private data class UpdaterConfig(
    val mode: String,
    val customUrl: String,
    val autoCheck: Boolean,
)

/**
 * Android 原生应用内更新器：检查 GitHub Release `android-latest.json`、
 * 支持国内镜像自动回落、下载并校验 SHA-256、调起系统安装器覆盖升级。
 * 挂载为 `window.MeshAndroidUpdater`，状态结构与前端 `UpdateState` / `UpdateConfig` 严格一致。
 */
class ApkUpdater(
    private val activity: Activity,
    private val webView: WebView,
) {
    companion object {
        private const val REPO = "__GITHUB_REPOSITORY__"
        private const val PREFS = "meshagent_android_updater"
        private const val KEY_MODE = "mode"
        private const val KEY_CUSTOM_URL = "custom_url"
        private const val KEY_AUTO_CHECK = "auto_check"
        private const val CONNECT_MS = 10_000
        private const val READ_MS = 25_000
        private const val MAX_REDIRECTS = 8
        private val BUILTIN_MIRRORS = listOf("https://ghfast.top/", "https://gh-proxy.org/")
        private val GITHUB_HOSTS = setOf(
            "github.com",
            "objects.githubusercontent.com",
            "release-assets.githubusercontent.com",
            "uploads.github.com",
        )
        private val SHA256_RE = Regex("^[0-9a-fA-F]{64}$")
    }

    private val executor = Executors.newSingleThreadExecutor()
    private val busyCheck = AtomicBoolean(false)
    private val busyInstall = AtomicBoolean(false)

    @Volatile private var destroyed = false
    @Volatile private var pendingManifest: AndroidReleaseManifest? = null
    @Volatile private var workingMirror: String? = null
    @Volatile private var downloadedApk: File? = null
    @Volatile private var downloadedVersion: String? = null
    @Volatile private var pendingInstallAfterPermission = false
    @Volatile private var stateJson: String = makeState("idle").toString()

    init {
        submit { cleanupStaleApks() }
    }

    @JavascriptInterface
    fun getStateJson(): String = stateJson

    @JavascriptInterface
    fun getConfigJson(): String = configJson(loadConfig()).toString()

    @JavascriptInterface
    fun setConfig(mode: String?, customUrl: String?, autoCheck: Boolean): String {
        val cleanMode = when (mode?.trim()) {
            "direct", "custom" -> mode.trim()
            else -> "auto"
        }
        val rawCustom = customUrl?.trim() ?: ""
        val cleanCustom = if (rawCustom.isEmpty()) {
            ""
        } else {
            normalizeMirror(rawCustom)
                ?: return JSONObject().put("error", "自定义镜像必须是有效的 https:// 网址").toString()
        }
        if (cleanMode == "custom" && cleanCustom.isEmpty()) {
            return JSONObject().put("error", "选择自定义镜像时请填写 https:// 镜像地址").toString()
        }
        val cfg = UpdaterConfig(cleanMode, cleanCustom, autoCheck)
        saveConfig(cfg)
        workingMirror = null
        return configJson(cfg).toString()
    }

    @JavascriptInterface
    fun check() {
        if (!busyCheck.compareAndSet(false, true)) return
        submit {
            try {
                emitState(makeState("checking"))
                val manifest = fetchManifest()
                val current = currentVersion()
                if (compareSemver(manifest.version, current) > 0) {
                    pendingManifest = manifest
                    emitState(
                        makeState("available")
                            .put("version", manifest.version)
                            .put("notes", JSONObject.NULL),
                    )
                } else {
                    pendingManifest = null
                    emitState(makeState("up_to_date"))
                }
            } catch (err: Exception) {
                emitState(makeState("error").put("message", err.message ?: "检查更新失败"))
            } finally {
                busyCheck.set(false)
            }
        }
    }

    @JavascriptInterface
    fun install() {
        val manifest = pendingManifest ?: run {
            emitState(makeState("error").put("message", "请先检查更新"))
            return
        }
        if (!busyInstall.compareAndSet(false, true)) return
        submit {
            try {
                val cached = downloadedApk
                val apk = if (
                    cached != null &&
                    cached.isFile &&
                    downloadedVersion == manifest.version &&
                    sha256File(cached).equals(manifest.sha256, ignoreCase = true)
                ) {
                    cached
                } else {
                    downloadAndVerify(manifest)
                }
                downloadedApk = apk
                downloadedVersion = manifest.version
                launchInstaller(apk, manifest.version)
            } catch (err: Exception) {
                emitState(makeState("error").put("message", err.message ?: "下载安装更新失败"))
            } finally {
                busyInstall.set(false)
            }
        }
    }

    /** 用户从系统安装器或“允许安装未知应用”设置页返回时续跑安装，取消安装则恢复为可重试状态避免永久转圈。 */
    fun onHostResume() {
        val manifest = pendingManifest
        if (pendingInstallAfterPermission) {
            val apk = downloadedApk
            val ver = downloadedVersion
            if (apk != null && ver != null && canInstallPackages() && apk.isFile) {
                pendingInstallAfterPermission = false
                launchInstaller(apk, ver)
                return
            }
            pendingInstallAfterPermission = false
        }
        if (manifest != null && !busyInstall.get() && stateJson.contains("\"status\":\"installing\"")) {
            emitState(
                makeState("available")
                    .put("version", manifest.version)
                    .put("notes", JSONObject.NULL),
            )
        }
    }

    fun destroy() {
        destroyed = true
        executor.shutdownNow()
    }

    private fun fetchManifest(): AndroidReleaseManifest {
        val rawUrl = "https://github.com/$REPO/releases/latest/download/android-latest.json"
        var lastError: Exception? = null
        for (prefix in orderedMirrors(workingMirror)) {
            val target = applyMirror(rawUrl, prefix)
            try {
                val body = httpGetText(target, prefix)
                val obj = JSONObject(body)
                val version = obj.optString("version", "").trim()
                val url = obj.optString("url", "").trim()
                val sha256 = obj.optString("sha256", "").trim()
                val size = obj.optLong("size", 0L)
                if (version.isEmpty() || !isAllowedReleaseAssetUrl(url) || !SHA256_RE.matches(sha256)) {
                    throw IOException("更新清单格式无效")
                }
                workingMirror = prefix
                return AndroidReleaseManifest(version, url, sha256, size)
            } catch (err: Exception) {
                lastError = err
            }
        }
        throw lastError ?: IOException("无法连接更新源，请检查网络")
    }

    private fun downloadAndVerify(manifest: AndroidReleaseManifest): File {
        val dir = File(activity.cacheDir, "updates").apply { mkdirs() }
        if (manifest.size > 0L && dir.usableSpace < manifest.size + 16L * 1024L * 1024L) {
            throw IOException("设备存储空间不足，请清理空间后重试")
        }
        val tmp = File(dir, "MeshAgent-${manifest.version}.apk.part")
        val dst = File(dir, "MeshAgent-${manifest.version}.apk")
        var lastError: Exception? = null

        for (prefix in orderedMirrors(workingMirror)) {
            val target = applyMirror(manifest.url, prefix)
            try {
                emitState(makeState("downloading").put("version", manifest.version).put("percent", 0))
                httpDownload(target, prefix, tmp, manifest.size, manifest.version)
                val actual = sha256File(tmp)
                if (!actual.equals(manifest.sha256, ignoreCase = true)) {
                    tmp.delete()
                    throw IOException("安装包校验失败，已拦截安装")
                }
                if (dst.exists()) dst.delete()
                if (!tmp.renameTo(dst)) throw IOException("保存安装包失败")
                workingMirror = prefix
                return dst
            } catch (err: Exception) {
                tmp.delete()
                lastError = err
            }
        }
        throw lastError ?: IOException("下载安装包失败")
    }

    private fun launchInstaller(apk: File, version: String) {
        if (!canInstallPackages()) {
            pendingInstallAfterPermission = true
            emitState(
                makeState("error")
                    .put("message", "请在系统设置中允许 MeshAgent 安装应用，授权后返回将自动继续"),
            )
            openUnknownSourcesSettings()
            return
        }
        pendingInstallAfterPermission = false
        emitState(makeState("installing").put("version", version))
        activity.runOnUiThread {
            try {
                val authority = "${activity.packageName}.apkupdate.fileprovider"
                val uri = FileProvider.getUriForFile(activity, authority, apk)
                val intent = Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(uri, "application/vnd.android.package-archive")
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
                }
                activity.startActivity(intent)
            } catch (err: Exception) {
                emitState(makeState("error").put("message", "无法调起系统安装器：${err.message ?: "未知错误"}"))
            }
        }
    }

    private fun httpGetText(url: String, mirrorPrefix: String?): String {
        val conn = openFollowed(url, mirrorPrefix)
        try {
            return conn.inputStream.bufferedReader(Charsets.UTF_8).use { it.readText() }
        } finally {
            conn.disconnect()
        }
    }

    private fun httpDownload(
        url: String,
        mirrorPrefix: String?,
        outFile: File,
        expectedSize: Long,
        version: String,
    ) {
        val conn = openFollowed(url, mirrorPrefix)
        try {
            val total = conn.contentLengthLong.takeIf { it > 0 } ?: expectedSize
            var readTotal = 0L
            var lastPercent = -1
            BufferedInputStream(conn.inputStream).use { input ->
                FileOutputStream(outFile).use { output ->
                    val buf = ByteArray(16 * 1024)
                    while (true) {
                        val n = input.read(buf)
                        if (n <= 0) break
                        output.write(buf, 0, n)
                        readTotal += n
                        if (total > 0) {
                            val pct = ((readTotal * 100) / total).toInt().coerceIn(0, 100)
                            if (pct != lastPercent) {
                                lastPercent = pct
                                emitState(
                                    makeState("downloading")
                                        .put("version", version)
                                        .put("percent", pct),
                                )
                            }
                        }
                    }
                }
            }
        } finally {
            conn.disconnect()
        }
    }

    private fun openFollowed(startUrl: String, mirrorPrefix: String?): HttpURLConnection {
        val mirrorHost = mirrorPrefix?.let { hostOf(it) }
        var current = startUrl
        for (hop in 0..MAX_REDIRECTS) {
            val conn = (URL(current).openConnection() as HttpURLConnection).apply {
                instanceFollowRedirects = false
                connectTimeout = CONNECT_MS
                readTimeout = READ_MS
                setRequestProperty("User-Agent", "MeshAgent-Android/${currentVersion()}")
            }
            val code = conn.responseCode
            if (code in 301..308) {
                val loc = conn.getHeaderField("Location")
                conn.disconnect()
                if (loc.isNullOrBlank()) throw IOException("重定向缺少目标地址")
                val resolved = URI(current).resolve(loc).toString()
                val nextHost = hostOf(resolved)
                if (!resolved.startsWith("https://") ||
                    (nextHost !in GITHUB_HOSTS && nextHost != mirrorHost)
                ) {
                    throw IOException("拒绝不受信任的更新跳转")
                }
                current = resolved
                continue
            }
            if (code !in 200..299) {
                conn.disconnect()
                throw IOException("更新源返回 HTTP $code")
            }
            return conn
        }
        throw IOException("更新源重定向次数过多")
    }

    /** 启动时清理所有未完成临时包与版本号不高于当前已装版本的旧 APK，不残留过期安装包占空间。 */
    private fun cleanupStaleApks() {
        val dir = File(activity.cacheDir, "updates")
        if (!dir.isDirectory) return
        val current = currentVersion()
        val apkRe = Regex("^MeshAgent-(.+)\\.apk$")
        dir.listFiles()?.forEach { file ->
            val name = file.name
            if (name.endsWith(".part")) {
                file.delete()
                return@forEach
            }
            val ver = apkRe.matchEntire(name)?.groupValues?.getOrNull(1)
            if (ver == null || compareSemver(ver, current) <= 0) {
                file.delete()
            }
        }
    }

    private fun canInstallPackages(): Boolean =
        Build.VERSION.SDK_INT < Build.VERSION_CODES.O || activity.packageManager.canRequestPackageInstalls()

    private fun openUnknownSourcesSettings() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        activity.runOnUiThread {
            val intent = Intent(
                Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                Uri.parse("package:${activity.packageName}"),
            )
            try {
                activity.startActivity(intent)
            } catch (_: Exception) {
                // 部分定制系统无此入口时静默忽略
            }
        }
    }

    private fun loadConfig(): UpdaterConfig {
        val prefs = activity.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val mode = when (prefs.getString(KEY_MODE, "auto")) {
            "direct", "custom" -> prefs.getString(KEY_MODE, "auto") ?: "auto"
            else -> "auto"
        }
        val customUrl = normalizeMirror(prefs.getString(KEY_CUSTOM_URL, "")) ?: ""
        val autoCheck = prefs.getBoolean(KEY_AUTO_CHECK, true)
        return UpdaterConfig(mode, customUrl, autoCheck)
    }

    private fun saveConfig(cfg: UpdaterConfig) {
        activity.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit()
            .putString(KEY_MODE, cfg.mode)
            .putString(KEY_CUSTOM_URL, cfg.customUrl)
            .putBoolean(KEY_AUTO_CHECK, cfg.autoCheck)
            .apply()
    }

    private fun configJson(cfg: UpdaterConfig): JSONObject {
        val arr = JSONArray()
        BUILTIN_MIRRORS.forEach { arr.put(it) }
        return JSONObject()
            .put("mode", cfg.mode)
            .put("customUrl", cfg.customUrl)
            .put("autoCheck", cfg.autoCheck)
            .put("builtinMirrors", arr)
    }

    private fun orderedMirrors(preferred: String?): List<String?> {
        val cfg = loadConfig()
        val out = ArrayList<String?>(5)
        fun add(p: String?) { if (!out.contains(p)) out.add(p) }
        if (cfg.mode == "direct") {
            add(null)
            return out
        }
        if (preferred != null) add(preferred)
        if (cfg.mode == "custom") normalizeMirror(cfg.customUrl)?.let { add(it) }
        BUILTIN_MIRRORS.forEach { add(it) }
        add(null)
        return out
    }

    private fun applyMirror(target: String, prefix: String?): String {
        val clean = normalizeMirror(prefix) ?: return target
        return if (hostOf(target) in GITHUB_HOSTS) "$clean$target" else target
    }

    private fun normalizeMirror(raw: String?): String? {
        val trimmed = raw?.trim().orEmpty()
        if (trimmed.isEmpty()) return null
        return try {
            val uri = URI(trimmed)
            val scheme = uri.scheme?.lowercase(Locale.US).orEmpty()
            val host = uri.host?.lowercase(Locale.US).orEmpty()
            if (scheme != "https" || host.isEmpty() || uri.userInfo != null ||
                uri.rawQuery != null || uri.rawFragment != null
            ) {
                return null
            }
            val port = if (uri.port != -1 && uri.port != 443) ":${uri.port}" else ""
            val path = (uri.rawPath ?: "").trimEnd('/')
            "$scheme://$host$port$path/"
        } catch (_: Exception) {
            null
        }
    }

    /** 严格锁定安装包地址必须来自本仓库 Releases 下载路径，防止镜像篡改清单指向任意第三方仓库。 */
    private fun isAllowedReleaseAssetUrl(url: String): Boolean =
        url.startsWith("https://github.com/$REPO/releases/download/") &&
            hostOf(url) == "github.com"

    private fun hostOf(url: String): String =
        try { URI(url).host?.lowercase(Locale.US).orEmpty() } catch (_: Exception) { "" }

    private fun sha256File(file: File): String {
        val digest = MessageDigest.getInstance("SHA-256")
        FileInputStream(file).use { input ->
            val buf = ByteArray(16 * 1024)
            while (true) {
                val n = input.read(buf)
                if (n <= 0) break
                digest.update(buf, 0, n)
            }
        }
        return digest.digest().joinToString("") { "%02x".format(it) }
    }

    private fun currentVersion(): String = try {
        activity.packageManager.getPackageInfo(activity.packageName, 0).versionName
            ?.trim()?.ifEmpty { "0.0.0" } ?: "0.0.0"
    } catch (_: Exception) {
        "0.0.0"
    }

    private fun compareSemver(a: String, b: String): Int {
        fun parts(v: String) = v.trim().removePrefix("v").removePrefix("V")
            .substringBefore("-").substringBefore("+")
            .split(".").map { it.toIntOrNull() ?: 0 }
        val pa = parts(a)
        val pb = parts(b)
        for (i in 0 until maxOf(pa.size, pb.size)) {
            val diff = (pa.getOrNull(i) ?: 0) - (pb.getOrNull(i) ?: 0)
            if (diff != 0) return diff
        }
        return 0
    }

    private fun makeState(status: String): JSONObject =
        JSONObject().put("status", status).put("current", currentVersion())

    private fun emitState(obj: JSONObject) {
        val json = obj.toString()
        stateJson = json
        if (destroyed) return
        val literal = JSONObject.quote(json)
        activity.runOnUiThread {
            if (!destroyed) {
                webView.evaluateJavascript(
                    "(function(){try{window.__meshAndroidUpdateState&&window.__meshAndroidUpdateState($literal)}catch(e){}})()",
                    null,
                )
            }
        }
    }

    private fun submit(block: () -> Unit) {
        if (destroyed || executor.isShutdown) return
        try {
            executor.execute(block)
        } catch (_: RejectedExecutionException) {
            // 页面销毁期间忽略
        }
    }
}
