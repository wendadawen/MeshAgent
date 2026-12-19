// 验证 Android 清单与 MainActivity 注入脚本的幂等性与完整性。

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  patchBuildGradleKts,
  patchMainActivityKt,
  patchManifestXml,
} from "./patch-android-manifest.mjs";

const SAMPLE_MANIFEST = `<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <application android:label="MeshAgent">
        <activity android:name=".MainActivity" android:exported="true" />
    </application>
</manifest>`;

test("patchManifestXml 注入权限、adjustResize、singleTop 与 FileProvider 且幂等", () => {
  const once = patchManifestXml(SAMPLE_MANIFEST);
  assert.match(once, /android\.permission\.ACCESS_NETWORK_STATE/);
  assert.match(once, /android\.permission\.CAMERA/);
  assert.match(once, /android\.permission\.REQUEST_INSTALL_PACKAGES/);
  assert.match(
    once,
    /android\.permission\.FOREGROUND_SERVICE_REMOTE_MESSAGING/,
  );
  assert.match(once, /android\.permission\.POST_NOTIFICATIONS/);
  assert.match(
    once,
    /android\.permission\.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS/,
  );
  assert.match(once, /android:windowSoftInputMode="adjustResize"/);
  assert.match(once, /android:launchMode="singleTop"/);
  assert.match(once, /android:name="\.ApkUpdateFileProvider"/);
  assert.match(once, /android:name="\.KeepAliveService"/);
  assert.equal(patchManifestXml(once), once);

  const withStandard = SAMPLE_MANIFEST.replace(
    'android:exported="true"',
    'android:exported="true" android:launchMode="standard"',
  );
  const replaced = patchManifestXml(withStandard);
  assert.match(replaced, /android:launchMode="singleTop"/);
  assert.doesNotMatch(replaced, /android:launchMode="standard"/);
  assert.equal(patchManifestXml(replaced), replaced);
});

test("patchMainActivityKt 注入安全区、返回键、通知 Intent 缓冲与权限桥接且幂等", () => {
  const raw =
    "package dev.meshagent.mobile\n\nclass MainActivity : TauriActivity()\n";
  const once = patchMainActivityKt(raw);
  assert.match(once, /import android\.content\.Intent/);
  assert.match(once, /import androidx\.lifecycle\.Lifecycle/);
  assert.match(once, /import androidx\.webkit\.WebViewCompat/);
  assert.match(once, /import androidx\.webkit\.WebViewFeature/);
  assert.match(
    once,
    /meshUpdater = updater[\s\S]+if \(lifecycle\.currentState\.isAtLeast\(Lifecycle\.State\.RESUMED\)\) \{\s*updater\.onHostResume\(\)\s*\}/,
  );
  assert.doesNotMatch(once, /override fun onCreate/);
  assert.doesNotMatch(once, /addJavascriptInterface/);
  assert.match(
    once,
    /WebViewFeature\.isFeatureSupported\(WebViewFeature\.WEB_MESSAGE_LISTENER\)/,
  );
  assert.match(once, /WebViewCompat\.addWebMessageListener/);
  assert.match(once, /"MeshAndroidBridge"/);
  assert.match(
    once,
    /"http:\/\/tauri\.localhost", "https:\/\/tauri\.localhost"/,
  );
  assert.match(once, /if \(BuildConfig\.DEBUG\)/);
  assert.match(once, /if \(!isMainFrame\) return@addWebMessageListener/);
  assert.match(once, /AndroidBridgeDispatcher\(webView, host, updater\)/);
  assert.match(once, /fitPageToVisibleArea/);
  assert.match(once, /__meshHandleBack/);
  assert.match(
    once,
    /if \(isFinishing \|\| isDestroyed \|\| meshWebView !== webView\) return@evaluateJavascript/,
  );
  assert.match(once, /ApkUpdater\(this, webView\)/);
  assert.match(once, /AndroidHostBridge\(this, webView\)/);
  assert.match(once, /host\.startNetworkMonitor\(\)/);
  assert.doesNotMatch(once, /meshHost\?\.abortAllSaveFiles\(\)/);
  assert.equal(once.match(/meshBridgeDispatcher\?\.destroy\(\)/g)?.length, 2);
  assert.equal(once.match(/meshHost\?\.destroy\(\)/g)?.length, 2);
  assert.match(once, /meshHost\?\.destroy\(\)/);
  assert.match(once, /KeepAliveService\.refreshNotification/);
  assert.match(once, /mesh-host-resume/);
  assert.match(once, /override fun onNewIntent\(intent: Intent\)/);
  assert.match(once, /@Volatile private var meshPluginLoadedOnce = false/);
  assert.match(once, /val wasPluginLoaded = meshPluginLoadedOnce/);
  assert.match(once, /meshPluginLoadedOnce = true/);
  assert.match(once, /if \(wasPluginLoaded && launchIntent != null\)/);
  assert.match(
    once,
    /setIntent\(launchIntent\)\s+super\.onNewIntent\(launchIntent\)/,
  );
  assert.match(once, /meshWebViewCreated/);
  assert.match(once, /meshPendingNotifyIntent/);
  assert.match(once, /launchIntent !== deferred/);
  assert.match(once, /captureNotificationIntent/);
  assert.match(once, /clearNotificationExtras/);
  assert.match(once, /candidate\.putExtra\(NOTIF_OBJ_EXTRA,/);
  assert.doesNotMatch(once, /getStringExtra\(NOTIF_OBJ_EXTRA\)\.isNullOrBlank/);
  assert.match(once, /action != "tap"/);
  assert.equal(patchMainActivityKt(once), once);
});

test("patchMainActivityKt 兼容 Tauri CLI 2.13.0 真实模板：保留 enableEdgeToEdge、不重复 onCreate 且幂等", () => {
  const tauri213Template = `package dev.meshagent.mobile

import android.os.Bundle
import androidx.activity.enableEdgeToEdge

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
  }
}
`;
  const once = patchMainActivityKt(tauri213Template);
  assert.match(once, /enableEdgeToEdge\(\)/);
  assert.equal((once.match(/override fun onCreate\b/g) ?? []).length, 1);
  assert.equal((once.match(/override fun onNewIntent\b/g) ?? []).length, 1);
  assert.equal((once.match(/override fun onWebViewCreate\b/g) ?? []).length, 1);
  assert.equal(patchMainActivityKt(once), once);
});

test("patchMainActivityKt 就地升级旧版桥接块时保留唯一补丁并幂等", () => {
  const legacyPatched = `package dev.meshagent.mobile

import android.content.Intent
import android.view.ViewGroup
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
    // MESHAGENT_ANDROID_BRIDGES
    private var legacy = true
    // MESHAGENT_ANDROID_BRIDGES_END
}
`;
  const upgraded = patchMainActivityKt(legacyPatched);
  assert.doesNotMatch(upgraded, /private var legacy = true/);
  assert.match(upgraded, /@Volatile private var meshPluginLoadedOnce = false/);
  assert.match(upgraded, /ApkUpdater\(this, webView\)/);
  assert.match(upgraded, /private fun removeBridgeListener\(target: WebView\?\)/);
  assert.match(
    upgraded,
    /WebViewCompat\.removeWebMessageListener\(target, "MeshAndroidBridge"\)/,
  );
  assert.match(
    upgraded,
    /override fun onWebViewCreate\(webView: WebView\)[\s\S]+removeBridgeListener\(meshWebView\)[\s\S]+meshBackCallback\?\.remove\(\)/,
  );
  assert.match(
    upgraded,
    /override fun onDestroy\(\)[\s\S]+removeBridgeListener\(meshWebView\)[\s\S]+meshBackCallback\?\.remove\(\)/,
  );
  assert.equal(patchMainActivityKt(upgraded), upgraded);
});

test("Android 原生保活、剪贴板与恢复安装源码满足关键不变量", () => {
  const readAndroidSrc = (name) =>
    readFileSync(
      fileURLToPath(new URL(`../android-src/${name}`, import.meta.url)),
      "utf8",
    );

  const keepAlive = readAndroidSrc("KeepAliveService.kt");
  assert.doesNotMatch(keepAlive, /ACTION_STOP/);
  assert.match(keepAlive, /File\(ctx\.cacheDir, NET_WAKE_SOCK_NAME\)/);
  assert.doesNotMatch(keepAlive, /ctx\.filesDir/);
  assert.match(keepAlive, /Log\.w\(TAG,/);
  assert.match(keepAlive, /ServiceCompat\.STOP_FOREGROUND_REMOVE/);
  assert.match(keepAlive, /stopSelf\(/);
  assert.match(keepAlive, /stateGeneration/);
  assert.doesNotMatch(keepAlive, /fun updateKeepAlive\(/);
  assert.match(keepAlive, /Build\.VERSION\.SDK_INT < Build\.VERSION_CODES\.N/);
  assert.match(keepAlive, /registerDefaultNetworkCallback/);
  assert.match(keepAlive, /unregisterNetworkCallback/);
  assert.match(
    keepAlive,
    /val active = cm\.activeNetwork[\s\S]+lastNetworkHandle = active\?\.networkHandle[\s\S]+registerDefaultNetworkCallback/,
  );
  assert.equal(keepAlive.match(/callback !== this/g)?.length, 3);
  assert.match(keepAlive, /override fun onAvailable\(/);
  assert.match(keepAlive, /override fun onLost\(/);
  assert.match(keepAlive, /override fun onCapabilitiesChanged\(/);
  assert.match(keepAlive, /TRANSPORT_WIFI/);
  assert.match(keepAlive, /TRANSPORT_CELLULAR/);
  assert.match(keepAlive, /removeCallbacks\(pendingNetworkResume\)/);
  assert.match(keepAlive, /postDelayed\(pendingNetworkResume/);
  assert.match(keepAlive, /NET_WAKE_SOCK_NAME = "net-wake\.sock"/);
  assert.doesNotMatch(keepAlive, /NET_WAKE_TIMEOUT_MS/);
  assert.doesNotMatch(keepAlive, /soTimeout\s*=[\s\S]*?sock\.connect\(/);
  assert.match(keepAlive, /isDaemon = true/);
  assert.match(keepAlive, /signalNativeNetworkWake/);
  assert.match(keepAlive, /LocalSocket\(LocalSocket\.SOCKET_STREAM\)/);
  assert.match(keepAlive, /LocalSocketAddress\.Namespace\.FILESYSTEM/);
  assert.match(keepAlive, /mesh-host-resume/);
  assert.match(keepAlive, /WeakReference<WebView>/);
  assert.match(keepAlive, /internal object DefaultNetworkMonitor/);
  assert.match(keepAlive, /private var refCount = 0/);
  assert.match(keepAlive, /DefaultNetworkMonitor\.acquire\(this\)/);
  assert.match(keepAlive, /DefaultNetworkMonitor\.release\(\)/);
  assert.match(
    keepAlive,
    /catch \(_: Exception\) \{\s*callback = null\s*lastNetworkHandle = null\s*lastTransportMask = 0\s*\}/,
  );

  const hostBridge = readAndroidSrc("AndroidHostBridge.kt");
  assert.doesNotMatch(hostBridge, /@JavascriptInterface/);
  assert.doesNotMatch(hostBridge, /fun updateKeepAlive\(/);
  assert.doesNotMatch(
    hostBridge,
    /@Synchronized\s+fun (beginSaveFile|writeSaveFileChunk|finishSaveFile|abortSaveFile)/,
  );
  assert.match(hostBridge, /private val savesLock = Any\(\)/);
  assert.match(hostBridge, /val ioLock: Any = Any\(\)/);
  assert.match(hostBridge, /isDaemon = true/);
  assert.match(hostBridge, /fun currentSavesGeneration\(\): Long/);
  assert.match(
    hostBridge,
    /fun beginSaveFile\(rawName: String\?, rawMime: String\?, expectedEpoch: Long\): String[\s\S]+savesGeneration != expectedEpoch/,
  );
  assert.match(hostBridge, /fun abortAllSaveFiles\(\)/);
  assert.match(
    hostBridge,
    /fun destroy\(\)[\s\S]+destroyed = true[\s\S]+abortAllSaveFiles\(\)/,
  );
  assert.match(
    hostBridge,
    /saveCleanup\.execute \{\s*for \(entry in drained\) cleanupPendingSave\(entry\)/,
  );
  assert.match(hostBridge, /parsed\.userInfo != null/);
  assert.match(hostBridge, /scheme != "https" && scheme != "http"/);
  assert.match(hostBridge, /SAFE_MIME_REGEX/);
  assert.match(hostBridge, /MAX_NAME_BYTES = 240/);
  assert.match(hostBridge, /truncateUtf8/);
  assert.match(hostBridge, /createNewFile\(\)/);
  assert.match(hostBridge, /fun startNetworkMonitor\(\)/);
  assert.match(hostBridge, /KeepAliveService\.bindWebView\(webView\)/);
  assert.match(hostBridge, /KeepAliveService\.unbindWebView\(webView\)/);
  assert.match(hostBridge, /DefaultNetworkMonitor\.acquire\(activity\)/);
  assert.match(hostBridge, /DefaultNetworkMonitor\.release\(\)/);
  assert.match(hostBridge, /Looper\.myLooper\(\) == Looper\.getMainLooper\(\)/);
  assert.match(hostBridge, /activity\.runOnUiThread/);
  assert.match(hostBridge, /CountDownLatch\(1\)/);
  assert.match(
    hostBridge,
    /latch\.await\(COPY_TIMEOUT_MS, TimeUnit\.MILLISECONDS\)/,
  );

  const dispatcher = readAndroidSrc("AndroidBridgeDispatcher.kt");
  assert.doesNotMatch(dispatcher, /@JavascriptInterface/);
  assert.match(dispatcher, /JavaScriptReplyProxy/);
  assert.match(dispatcher, /isDaemon = true/);
  assert.match(dispatcher, /"abortAllSaveFiles"/);
  assert.match(
    dispatcher,
    /val expectedEpoch = host\.currentSavesGeneration\(\)[\s\S]+runAsync\(id, replyProxy\)[\s\S]+host\.beginSaveFile\(fileName, mimeType, expectedEpoch\)/,
  );
  assert.match(dispatcher, /"installLocalApk"/);

  const apkUpdater = readAndroidSrc("ApkUpdater.kt");
  assert.doesNotMatch(apkUpdater, /@JavascriptInterface/);
  assert.equal(
    apkUpdater.match(/Thread\.currentThread\(\)\.interrupt\(\)/g)?.length,
    2,
  );
  assert.match(apkUpdater, /endsWith\("\.apk"\)/);
  const unknownSourcesBlock = apkUpdater.slice(
    apkUpdater.indexOf("private fun openUnknownSourcesSettings(): Boolean"),
  );
  assert.match(
    unknownSourcesBlock,
    /activity\.isFinishing \|\| activity\.isDestroyed/,
  );
  assert.match(unknownSourcesBlock, /Log\.w\(TAG,/);
  assert.match(apkUpdater, /if \(!openUnknownSourcesSettings\(\)\)/);
  const installBlock = apkUpdater.slice(
    apkUpdater.indexOf("fun installLocalApk("),
    apkUpdater.indexOf("fun onHostResume()"),
  );
  assert.ok(
    installBlock.indexOf("savePendingApk(apk.path)") !== -1 &&
      installBlock.indexOf("savePendingApk(apk.path)") <
        installBlock.indexOf("openUnknownSourcesSettings()"),
    "installLocalApk 应先落盘 pending_apk_path 再跳转系统权限设置页",
  );
  assert.match(apkUpdater, /private val webView: WebView/);
  assert.match(apkUpdater, /Executors\.newSingleThreadExecutor/);
  assert.match(apkUpdater, /worker\.execute/);
  assert.match(apkUpdater, /worker\.shutdownNow\(\)/);
  assert.match(apkUpdater, /webView\.post/);
  assert.doesNotMatch(apkUpdater, /mesh-apk-install-error/);
  const resumeBlock = apkUpdater.slice(
    apkUpdater.indexOf("fun onHostResume()"),
    apkUpdater.indexOf("fun destroy()"),
  );
  assert.ok(
    resumeBlock.indexOf("savePendingApk(null)") !== -1 &&
      resumeBlock.indexOf("savePendingApk(null)") <
        resumeBlock.indexOf("!canInstallPackages()"),
    "onHostResume 应在检查未授权前清理 pending_apk_path",
  );
});

test("patchBuildGradleKts 注入去重复 Rust 编译、跳过 lintVital 与按需 R8 开关且幂等", () => {
  const sampleTauri213 = `plugins {
    id("com.android.application")
    id("rust")
}
android {
    buildTypes {
        getByName("release") {
            optimization {
               enable = true
            }
        }
    }
}
`;
  const once = patchBuildGradleKts(sampleTauri213);
  assert.match(once, /MESH_SKIP_GRADLE_RUST_BUILD/);
  assert.match(once, /rustTaskAbi/);
  assert.match(once, /libmesh_mobile_lib\.so/);
  assert.match(once, /lintVital/);
  assert.match(once, /MESH_ANDROID_MINIFY/);
  assert.doesNotMatch(once, /enable = true/);
  assert.match(once, /providers\.environmentVariable/);
  assert.match(once, /enabled = false/);
  assert.doesNotMatch(once, /onlyIf/);
  assert.equal(patchBuildGradleKts(once), once);

  assert.throws(
    () =>
      patchMainActivityKt(
        "package dev.meshagent.mobile\nclass MainActivity : TauriActivity() {\n  // MESHAGENT_ANDROID_BRIDGES\n}\n",
      ),
    /桥接块标记不完整/,
  );
});
