// 在 `tauri android init` 生成原生工程后，注入权限、安全区、返回键、扫码与自动更新桥接。

import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

// 内容未变时不重写文件，保留原有 mtime 以便 Gradle 与 Cargo 复用增量缓存。
function writeTextIfChanged(filePath, content) {
  if (existsSync(filePath) && readFileSync(filePath, "utf8") === content) {
    return;
  }
  writeFileSync(filePath, content);
}

function copyFileIfChanged(srcPath, destPath) {
  if (
    existsSync(destPath) &&
    readFileSync(destPath).equals(readFileSync(srcPath))
  ) {
    return;
  }
  copyFileSync(srcPath, destPath);
}

const BRIDGE_START = "// MESHAGENT_ANDROID_BRIDGES";
const BRIDGE_END = "// MESHAGENT_ANDROID_BRIDGES_END";
const SKIP_DUP_RUST_START = "// MESHAGENT_SKIP_DUP_RUST";
const SKIP_DUP_RUST_END = "// MESHAGENT_SKIP_DUP_RUST_END";
const RELEASE_MINIFY_EXPR =
  'providers.environmentVariable("MESH_ANDROID_MINIFY").orNull == "1"';

// 1. tauri android build 在调用 Gradle 前已编译并软链 libmesh_mobile_lib.so，按 ABI 精确跳过 Gradle 二次重编（tauri#15910）。
// 2. CI 正式打包时跳过耗时的 lintVital 静态分析（不改变 APK 产物字节，节省约 25-35s）。
const SKIP_DUP_RUST_BLOCK = `${SKIP_DUP_RUST_START}
if (providers.environmentVariable("MESH_SKIP_GRADLE_RUST_BUILD").orNull == "1") {
    val rustTaskAbi = mapOf(
        "rustBuildArm64Release" to "arm64-v8a",
        "rustBuildArmRelease" to "armeabi-v7a",
        "rustBuildX86_64Release" to "x86_64",
        "rustBuildX86Release" to "x86",
    )
    tasks.matching { it.name in rustTaskAbi }.configureEach {
        val abi = rustTaskAbi.getValue(name)
        if (layout.projectDirectory.file("src/main/jniLibs/\$abi/libmesh_mobile_lib.so").asFile.exists()) {
            enabled = false
        }
    }
    tasks.matching { it.name.contains("lintVital", ignoreCase = true) }.configureEach {
        enabled = false
    }
}
${SKIP_DUP_RUST_END}`;

const REQUIRED_PERMISSIONS = [
  '<uses-permission android:name="android.permission.INTERNET" />',
  '<uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />',
  '<uses-permission android:name="android.permission.CAMERA" />',
  '<uses-feature android:name="android.hardware.camera" android:required="false" />',
  '<uses-permission android:name="android.permission.REQUEST_INSTALL_PACKAGES" />',
  '<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />',
  '<uses-permission android:name="android.permission.FOREGROUND_SERVICE_REMOTE_MESSAGING" />',
  '<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />',
  '<uses-permission android:name="android.permission.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS" />',
];

const KEEP_ALIVE_SERVICE_XML = `        <service
            android:name=".KeepAliveService"
            android:exported="false"
            android:foregroundServiceType="remoteMessaging" />`;

const FILE_PROVIDER_XML = `        <provider
            android:name=".ApkUpdateFileProvider"
            android:authorities="\${applicationId}.apkupdate.fileprovider"
            android:exported="false"
            android:grantUriPermissions="true">
            <meta-data
                android:name="android.support.FILE_PROVIDER_PATHS"
                android:resource="@xml/apk_update_paths" />
        </provider>`;

const MAIN_ACTIVITY_BRIDGES = `    ${BRIDGE_START}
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
        candidate.putExtra(NOTIF_OBJ_EXTRA, "{\\"id\\":$notifId}")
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

    override fun onResume() {
        super.onResume()
        meshUpdater?.onHostResume()
        KeepAliveService.refreshNotification(this)
        meshWebView?.evaluateJavascript(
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
    ${BRIDGE_END}`;

function upsertActivityAttr(tag, attr, value) {
  const escaped = attr.replace(":", "\\:");
  const pattern = new RegExp(`${escaped}="[^"]*"`);
  if (pattern.test(tag)) {
    return tag.replace(pattern, `${attr}="${value}"`);
  }
  return tag.replace("<activity", `<activity\n            ${attr}="${value}"`);
}

export function patchManifestXml(rawXml) {
  let xml = rawXml;
  if (!xml.includes("<application") || !xml.includes("</application>")) {
    throw new Error(
      "patch-android-manifest: AndroidManifest.xml 缺少 <application> 标签",
    );
  }
  const additions = REQUIRED_PERMISSIONS.filter((line) => !xml.includes(line));
  if (additions.length > 0) {
    const inserted = additions.map((line) => `    ${line}`).join("\n");
    xml = xml.replace("<application", `${inserted}\n    <application`);
  }
  xml = xml.replace(
    /<activity\b[^>]*android:name="\.MainActivity"[^>]*>/s,
    (tag) => {
      let next = upsertActivityAttr(
        tag,
        "android:windowSoftInputMode",
        "adjustResize",
      );
      next = upsertActivityAttr(next, "android:launchMode", "singleTop");
      return next;
    },
  );
  const appComponents = [];
  if (!xml.includes('android:name=".ApkUpdateFileProvider"')) {
    appComponents.push(FILE_PROVIDER_XML);
  }
  if (!xml.includes('android:name=".KeepAliveService"')) {
    appComponents.push(KEEP_ALIVE_SERVICE_XML);
  }
  if (appComponents.length > 0) {
    xml = xml.replace(
      "</application>",
      `${appComponents.join("\n")}\n    </application>`,
    );
  }
  return xml;
}

export function patchMainActivityKt(rawSource) {
  let source = rawSource;
  // 若已注入块标记，就地替换以支持升级后重新执行脚本刷新桥接代码。
  const startIdx = source.indexOf(`    ${BRIDGE_START}`);
  const endIdx = source.indexOf(BRIDGE_END);
  const hasStart = source.includes(BRIDGE_START);
  const hasEnd = source.includes(BRIDGE_END);
  if (startIdx !== -1 && endIdx !== -1 && endIdx > startIdx) {
    source =
      source.slice(0, startIdx) +
      MAIN_ACTIVITY_BRIDGES +
      source.slice(endIdx + BRIDGE_END.length);
  } else if (hasStart || hasEnd) {
    throw new Error(
      "patch-android-manifest: MainActivity.kt 桥接块标记不完整或缩进不匹配",
    );
  }
  for (const importLine of [
    "import android.content.Intent",
    "import android.view.ViewGroup",
    "import android.webkit.WebView",
    "import androidx.activity.OnBackPressedCallback",
    "import androidx.core.view.ViewCompat",
    "import androidx.core.view.WindowInsetsCompat",
    "import androidx.lifecycle.Lifecycle",
    "import androidx.webkit.WebViewCompat",
    "import androidx.webkit.WebViewFeature",
  ]) {
    if (!source.includes(importLine)) {
      const pkgMatch = source.match(/^package\s+[^\r\n]+/m);
      if (!pkgMatch) {
        throw new Error(
          "patch-android-manifest: MainActivity.kt 缺少 package 声明",
        );
      }
      const insertAt = pkgMatch.index + pkgMatch[0].length;
      source = `${source.slice(0, insertAt)}\n${importLine}${source.slice(insertAt)}`;
    }
  }
  if (source.includes(BRIDGE_START)) {
    return source;
  }
  const classMatch = source.match(
    /class\s+MainActivity\s*:\s*TauriActivity\(\s*\)/,
  );
  if (!classMatch) {
    throw new Error(
      "patch-android-manifest: MainActivity.kt 缺少 MainActivity 类定义",
    );
  }
  const afterHeader = classMatch.index + classMatch[0].length;
  const rest = source.slice(afterHeader);
  const openRel = rest.search(/\{/);
  if (openRel === -1) {
    return `${source.slice(0, afterHeader)} {\n${MAIN_ACTIVITY_BRIDGES}\n}\n${rest.replace(/^\s*/, "")}`;
  }
  const closeIdx = source.lastIndexOf("}");
  if (closeIdx <= afterHeader + openRel) {
    throw new Error("patch-android-manifest: MainActivity.kt 大括号不匹配");
  }
  const beforeClose = source.slice(0, closeIdx).replace(/[ \t]*$/, "");
  const sep =
    beforeClose.endsWith("{") || !beforeClose.endsWith("\n") ? "\n" : "";
  return `${beforeClose}${sep}${MAIN_ACTIVITY_BRIDGES}\n${source.slice(closeIdx)}`;
}

export function patchBuildGradleKts(rawSource) {
  // 业务逻辑全部在 Rust 与 WebView 中，默认关闭 R8 全量字节码裁剪（节省约 40-50s），需要时可通过 MESH_ANDROID_MINIFY=1 开启。
  let source = rawSource.replace(
    /optimization\s*\{\s*enable\s*=\s*true\s*\}/,
    `optimization {\n               enable = ${RELEASE_MINIFY_EXPR}\n            }`,
  );
  const startIdx = source.indexOf(SKIP_DUP_RUST_START);
  const endIdx = source.indexOf(SKIP_DUP_RUST_END);
  if (startIdx !== -1 && endIdx !== -1 && endIdx > startIdx) {
    return (
      source.slice(0, startIdx) +
      SKIP_DUP_RUST_BLOCK +
      source.slice(endIdx + SKIP_DUP_RUST_END.length)
    );
  }
  if (startIdx !== -1 || endIdx !== -1) {
    throw new Error(
      "patch-android-manifest: build.gradle.kts 跳过重复编译块标记不完整",
    );
  }
  const trimmed = source.replace(/\s*$/, "");
  return `${trimmed}\n\n${SKIP_DUP_RUST_BLOCK}\n`;
}

export function applyAndroidPatches(androidGenRoot, opts = {}) {
  const srcDir =
    opts.srcDir ?? fileURLToPath(new URL("../android-src", import.meta.url));
  const mainDir = path.join(androidGenRoot, "app", "src", "main");
  const manifestPath = path.join(mainDir, "AndroidManifest.xml");
  if (!existsSync(manifestPath)) {
    throw new Error(`patch-android-manifest: 找不到 ${manifestPath}`);
  }
  writeTextIfChanged(
    manifestPath,
    patchManifestXml(readFileSync(manifestPath, "utf8")),
  );

  const xmlDir = path.join(mainDir, "res", "xml");
  mkdirSync(xmlDir, { recursive: true });
  copyFileIfChanged(
    path.join(srcDir, "apk_update_paths.xml"),
    path.join(xmlDir, "apk_update_paths.xml"),
  );

  const drawableDir = path.join(mainDir, "res", "drawable");
  mkdirSync(drawableDir, { recursive: true });
  copyFileIfChanged(
    path.join(srcDir, "ic_stat_meshagent.xml"),
    path.join(drawableDir, "ic_stat_meshagent.xml"),
  );

  const pkgDir = path.join(mainDir, "java", "dev", "meshagent", "mobile");
  mkdirSync(pkgDir, { recursive: true });
  for (const name of [
    "ApkUpdateFileProvider.kt",
    "AndroidBridgeDispatcher.kt",
    "AndroidHostBridge.kt",
    "KeepAliveService.kt",
    "ApkUpdater.kt",
  ]) {
    copyFileIfChanged(path.join(srcDir, name), path.join(pkgDir, name));
  }

  const mainActivityPath = path.join(pkgDir, "MainActivity.kt");
  if (!existsSync(mainActivityPath)) {
    throw new Error(`patch-android-manifest: 找不到 ${mainActivityPath}`);
  }
  writeTextIfChanged(
    mainActivityPath,
    patchMainActivityKt(readFileSync(mainActivityPath, "utf8")),
  );

  const buildGradlePath = path.join(androidGenRoot, "app", "build.gradle.kts");
  if (existsSync(buildGradlePath)) {
    writeTextIfChanged(
      buildGradlePath,
      patchBuildGradleKts(readFileSync(buildGradlePath, "utf8")),
    );
  }
  return { manifestPath, mainActivityPath, buildGradlePath, pkgDir, xmlDir };
}

const isCli =
  process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href;
if (isCli) {
  const androidGenRoot = fileURLToPath(
    new URL("../src-tauri/gen/android", import.meta.url),
  );
  const res = applyAndroidPatches(androidGenRoot);
  console.log(
    "patch-android-manifest: 已更新",
    res.manifestPath,
    "与",
    res.mainActivityPath,
  );
}
