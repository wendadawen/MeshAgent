// 验证 Android 清单与 MainActivity 注入脚本的幂等性与完整性。

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  patchBuildGradleKts,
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

test("Android 原生入口、保活、剪贴板与恢复安装源码满足关键不变量", () => {
  const readAndroidSrc = (name) =>
    readFileSync(
      fileURLToPath(new URL(`../android-src/${name}`, import.meta.url)),
      "utf8",
    );

  const mainActivity = readAndroidSrc("MainActivity.kt");
  assert.match(mainActivity, /enableEdgeToEdge\(\)/);
  assert.match(
    mainActivity,
    /meshUpdater = updater[\s\S]+if \(lifecycle\.currentState\.isAtLeast\(Lifecycle\.State\.RESUMED\)\) \{\s*updater\.onHostResume\(\)\s*\}/,
  );
  assert.doesNotMatch(mainActivity, /addJavascriptInterface/);
  assert.match(
    mainActivity,
    /WebViewFeature\.isFeatureSupported\(WebViewFeature\.WEB_MESSAGE_LISTENER\)/,
  );
  assert.match(mainActivity, /WebViewCompat\.addWebMessageListener/);
  assert.match(mainActivity, /WebViewCompat\.removeWebMessageListener/);
  assert.match(mainActivity, /"MeshAndroidBridge"/);
  assert.match(
    mainActivity,
    /"http:\/\/tauri\.localhost", "https:\/\/tauri\.localhost"/,
  );
  assert.match(mainActivity, /if \(BuildConfig\.DEBUG\)/);
  assert.match(mainActivity, /if \(!isMainFrame\) return@addWebMessageListener/);
  assert.match(
    mainActivity,
    /AndroidBridgeDispatcher\(webView, host, updater\)/,
  );
  assert.match(mainActivity, /fitPageToVisibleArea/);
  assert.match(mainActivity, /__meshHandleBack/);
  assert.match(
    mainActivity,
    /if \(isFinishing \|\| isDestroyed \|\| meshWebView !== webView\) return@evaluateJavascript/,
  );
  assert.match(mainActivity, /ApkUpdater\(this, webView\)/);
  assert.match(mainActivity, /AndroidHostBridge\(this, webView\)/);
  assert.match(mainActivity, /host\.startNetworkMonitor\(\)/);
  assert.equal(
    mainActivity.match(/meshBridgeDispatcher\?\.destroy\(\)/g)?.length,
    2,
  );
  assert.equal(mainActivity.match(/meshHost\?\.destroy\(\)/g)?.length, 2);
  assert.match(mainActivity, /KeepAliveService\.refreshNotification/);
  assert.match(mainActivity, /mesh-host-resume/);
  assert.match(mainActivity, /setRendererPriorityPolicy\(priority, false\)/);
  assert.match(mainActivity, /WebView\.RENDERER_PRIORITY_IMPORTANT/);
  assert.match(mainActivity, /WebView\.RENDERER_PRIORITY_BOUND/);
  assert.match(mainActivity, /webView\.invalidate\(\)/);
  assert.match(mainActivity, /webView\.requestLayout\(\)/);
  assert.match(mainActivity, /@Volatile private var meshPluginLoadedOnce = false/);
  assert.match(mainActivity, /captureNotificationIntent/);
  assert.match(mainActivity, /clearNotificationExtras/);
  assert.match(mainActivity, /candidate\.putExtra\(NOTIF_OBJ_EXTRA,/);
  assert.match(mainActivity, /action != "tap"/);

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
  assert.match(hostBridge, /internal fun <T> runOnUiThreadBlocking\(/);
  assert.match(hostBridge, /activity\.isFinishing \|\| activity\.isDestroyed/);
  assert.match(hostBridge, /Looper\.myLooper\(\) == Looper\.getMainLooper\(\)/);
  assert.match(hostBridge, /activity\.runOnUiThread/);
  assert.match(hostBridge, /CountDownLatch\(1\)/);
  assert.match(hostBridge, /latch\.await\(timeoutMs, TimeUnit\.MILLISECONDS\)/);
  assert.match(hostBridge, /Thread\.currentThread\(\)\.interrupt\(\)/);
  assert.match(
    hostBridge,
    /fun copyText\(text: String\?\): Boolean[\s\S]+runOnUiThreadBlocking\(activity, COPY_TIMEOUT_MS,/,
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
    apkUpdater.match(/runOnUiThreadBlocking\(activity,/g)?.length,
    2,
  );
  assert.match(apkUpdater, /endsWith\("\.apk"\)/);
  const unknownSourcesBlock = apkUpdater.slice(
    apkUpdater.indexOf("private fun openUnknownSourcesSettings(): Boolean"),
  );
  assert.match(unknownSourcesBlock, /runOnUiThreadBlocking\(activity,/);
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
});
