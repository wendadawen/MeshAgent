// 验证 Android 清单、Gradle 补丁、自动源码扫描复制与原生源码关键不变量。

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  applyAndroidPatches,
  isCliEntrypoint,
  patchBuildGradleKts,
  patchManifestXml,
} from "./patch-android-manifest.mjs";

const ANDROID_SRC_DIR = fileURLToPath(
  new URL("../android-src", import.meta.url),
);

const EXPECTED_KOTLIN_FILES = [
  "AndroidBridgeDispatcher.kt",
  "AndroidFileSaver.kt",
  "AndroidHostBridge.kt",
  "ApkUpdateFileProvider.kt",
  "ApkUpdater.kt",
  "DefaultNetworkMonitor.kt",
  "KeepAliveService.kt",
  "MainActivity.kt",
];

const SAMPLE_MANIFEST = `<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <application android:label="MeshAgent">
        <activity android:name=".MainActivity" android:exported="true" />
    </application>
</manifest>`;

const SAMPLE_BUILD_GRADLE = `plugins {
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

function readAndroidSrc(name) {
  return readFileSync(path.join(ANDROID_SRC_DIR, name), "utf8");
}

// 剥离 Kotlin 行注释与块注释（保留字符串字面量内的 `http://` 等内容），避免注释干扰源码计数与断言。
function stripKotlinComments(source) {
  return source.replace(
    /"""[\s\S]*?"""|"(?:\\.|[^"\\])*"|\/\*[\s\S]*?\*\/|\/\/[^\n]*/g,
    (token) => (token.startsWith('"') ? token : ""),
  );
}

function readAndroidKotlinCode(name) {
  return stripKotlinComments(readAndroidSrc(name));
}

function withTempDir(fn) {
  const dir = mkdtempSync(path.join(tmpdir(), "mesh-android-patch-"));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function setupFakeGenRoot(
  root,
  { manifest = SAMPLE_MANIFEST, gradle = SAMPLE_BUILD_GRADLE } = {},
) {
  const mainDir = path.join(root, "app", "src", "main");
  mkdirSync(mainDir, { recursive: true });
  if (manifest !== null) {
    writeFileSync(path.join(mainDir, "AndroidManifest.xml"), manifest);
  }
  if (gradle !== null) {
    writeFileSync(path.join(root, "app", "build.gradle.kts"), gradle);
  }
  return root;
}

test("patchManifestXml 注入权限、adjustResize、singleTask 与 FileProvider 且幂等", () => {
  const once = patchManifestXml(SAMPLE_MANIFEST);
  assert.match(once, /android\.permission\.ACCESS_NETWORK_STATE/);
  assert.match(once, /android\.permission\.CAMERA/);
  assert.match(once, /android\.permission\.REQUEST_INSTALL_PACKAGES/);
  assert.match(once, /android\.permission\.FOREGROUND_SERVICE_REMOTE_MESSAGING/);
  assert.match(once, /android\.permission\.POST_NOTIFICATIONS/);
  assert.match(once, /android\.permission\.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS/);
  assert.match(once, /android:allowBackup="false"/);
  assert.match(once, /android:fullBackupContent="false"/);
  assert.equal(once.match(/android:allowBackup=/g)?.length, 1);
  assert.equal(once.match(/android:fullBackupContent=/g)?.length, 1);
  assert.match(once, /android:windowSoftInputMode="adjustResize"/);
  assert.match(once, /android:launchMode="singleTask"/);
  assert.match(once, /android:name="\.ApkUpdateFileProvider"/);
  assert.match(once, /android:name="\.KeepAliveService"/);
  assert.equal(patchManifestXml(once), once);

  const withStandard = SAMPLE_MANIFEST.replace(
    '<application android:label="MeshAgent">',
    '<application android:label="MeshAgent" android:allowBackup="true">',
  ).replace(
    'android:exported="true"',
    'android:exported="true" android:launchMode="standard"',
  );
  const replaced = patchManifestXml(withStandard);
  assert.match(replaced, /android:allowBackup="false"/);
  assert.doesNotMatch(replaced, /android:allowBackup="true"/);
  assert.equal(replaced.match(/android:allowBackup=/g)?.length, 1);
  assert.match(replaced, /android:launchMode="singleTask"/);
  assert.doesNotMatch(replaced, /android:launchMode="standard"/);
  assert.equal(patchManifestXml(replaced), replaced);
});

test("patchBuildGradleKts 注入去重复 Rust 编译、跳过 lintVital 与按需 R8 开关且幂等", () => {
  const once = patchBuildGradleKts(SAMPLE_BUILD_GRADLE);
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

  // 旧版跳过重复编译块应被原地替换为最新模板且保持幂等。
  const stale = once.replace(/rustTaskAbi[\s\S]*?enabled = false/, "// stale");
  assert.equal(patchBuildGradleKts(stale), once);

  // 同前缀的普通注释不得被误判为 SKIP_DUP_RUST_START，也不得被吞掉。
  const withPrefixComment = `${SAMPLE_BUILD_GRADLE}// MESHAGENT_SKIP_DUP_RUST_CUSTOM\n`;
  const patchedWithPrefix = patchBuildGradleKts(withPrefixComment);
  assert.match(patchedWithPrefix, /^\/\/ MESHAGENT_SKIP_DUP_RUST_CUSTOM$/m);
  assert.match(patchedWithPrefix, /^\/\/ MESHAGENT_SKIP_DUP_RUST$/m);
  assert.match(patchedWithPrefix, /^\/\/ MESHAGENT_SKIP_DUP_RUST_END$/m);
  assert.equal(patchBuildGradleKts(patchedWithPrefix), patchedWithPrefix);

  // Windows CRLF 换行下二次执行保持幂等且不重复追加跳过编译块。
  const crlfPatched = once.replaceAll("\n", "\r\n");
  const normalizedCrlf = patchBuildGradleKts(crlfPatched);
  assert.equal(patchBuildGradleKts(normalizedCrlf), normalizedCrlf);
  assert.equal(normalizedCrlf.match(/^\/\/ MESHAGENT_SKIP_DUP_RUST\r?$/gm)?.length, 1);
  assert.equal(normalizedCrlf.match(/^\/\/ MESHAGENT_SKIP_DUP_RUST_END\r?$/gm)?.length, 1);
});

test("patchManifestXml 跳过 XML 注释、兼容单引号与无空格自闭合且支持软链 CLI 入口", () => {
  const commented = `<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <!-- 旧配置示例 <application android:allowBackup="true"><uses-permission android:name="android.permission.CAMERA" /><activity android:name=".MainActivity" /></application> -->
    <uses-permission android:name="android.permission.INTERNET"/>
    <uses-permission android:name = 'android.permission.CAMERA'/>
    <application android:label='android:allowBackup="true"' android:allowBackup = 'true'>
        <activity android:name = '.MainActivity' android:launchMode='standard' android:windowSoftInputMode = 'stateHidden' />
    </application>
</manifest>`;
  const patched = patchManifestXml(commented);
  // 注释保持原样，权限与属性必须注入真实标签而非注释内部。
  assert.match(patched, /<!-- 旧配置示例 <application android:allowBackup="true"><uses-permission android:name="android\.permission\.CAMERA" \/><activity android:name="\.MainActivity" \/><\/application> -->/);
  const noComment = patched.replace(/<!--[\s\S]*?-->/g, "");
  assert.equal(noComment.match(/android\.permission\.INTERNET/g)?.length, 1);
  assert.equal(noComment.match(/android\.permission\.CAMERA/g)?.length, 1);
  assert.equal(noComment.match(/android\.permission\.POST_NOTIFICATIONS/g)?.length, 1);
  assert.equal(noComment.match(/android:allowBackup="false"/g)?.length, 1);
  assert.doesNotMatch(noComment, /android:allowBackup\s*=\s*'true'/);
  assert.match(noComment, /android:label='android:allowBackup="true"'/);
  assert.equal(noComment.match(/android:launchMode="singleTask"/g)?.length, 1);
  assert.equal(noComment.match(/android:windowSoftInputMode="adjustResize"/g)?.length, 1);
  assert.match(noComment, /android:name="\.ApkUpdateFileProvider"/);
  assert.match(noComment, /android:name="\.KeepAliveService"/);
  assert.equal(patchManifestXml(patched), patched);

  // 仅注释里出现 <application> 时必须 fail-fast 抛错。
  assert.throws(
    () => patchManifestXml(`<manifest><!-- <application></application> --></manifest>`),
    /缺少 <application> 标签/,
  );

  // 软链路径调用 CLI 入口不得静默空转。
  const scriptPath = fileURLToPath(new URL("./patch-android-manifest.mjs", import.meta.url));
  withTempDir((dir) => {
    const linkPath = path.join(dir, "patch-link.mjs");
    symlinkSync(scriptPath, linkPath);
    assert.equal(isCliEntrypoint(linkPath, pathToFileURL(scriptPath).href), true);
    assert.equal(isCliEntrypoint(path.join(dir, "other.mjs"), pathToFileURL(scriptPath).href), false);
    const genManifest = path.join(ANDROID_SRC_DIR, "../src-tauri/gen/android/app/src/main/AndroidManifest.xml");
    if (!existsSync(genManifest)) {
      assert.throws(() => execFileSync(process.execPath, [linkPath], { stdio: "pipe" }), /找不到.*AndroidManifest\.xml/);
    }
  });
});

test("关键正则或标记失配时 patchManifestXml 与 patchBuildGradleKts 立即 fail-fast 抛错", () => {
  assert.throws(() => patchManifestXml("<manifest></manifest>"), /缺少 <application> 标签/);
  assert.throws(
    () => patchManifestXml(`<manifest><application><activity android:name=".OtherActivity" /></application></manifest>`),
    /缺少 android:name="\.MainActivity" 的 <activity> 标签/,
  );
  assert.throws(
    () => patchBuildGradleKts(`android { buildTypes { getByName("release") {} } }`),
    /缺少预期的 optimization \{ enable = true \} 配置块/,
  );
  assert.throws(
    () => patchBuildGradleKts(`${SAMPLE_BUILD_GRADLE}\n// MESHAGENT_SKIP_DUP_RUST\n// broken\n`),
    /跳过重复编译块标记不完整/,
  );
  assert.throws(
    () => patchBuildGradleKts(`${SAMPLE_BUILD_GRADLE}\n// MESHAGENT_SKIP_DUP_RUST_END\n`),
    /跳过重复编译块标记不完整/,
  );
});

test("applyAndroidPatches 自动扫描复制全部 8 个 .kt 与资源文件，并在缺失关键文件时 fail-fast", () => {
  withTempDir((genRoot) => {
    setupFakeGenRoot(genRoot);
    const res = applyAndroidPatches(genRoot);

    const copiedKotlin = readdirSync(res.pkgDir)
      .filter((name) => name.endsWith(".kt"))
      .sort();
    assert.deepEqual(copiedKotlin, EXPECTED_KOTLIN_FILES);
    assert.equal(copiedKotlin.length, 8);
    for (const name of EXPECTED_KOTLIN_FILES) {
      assert.equal(
        readFileSync(path.join(res.pkgDir, name), "utf8"),
        readAndroidSrc(name),
        `${name} 复制内容应与源码完全一致`,
      );
    }

    assert.equal(readFileSync(path.join(res.xmlDir, "apk_update_paths.xml"), "utf8"), readAndroidSrc("apk_update_paths.xml"));
    assert.equal(
      readFileSync(path.join(genRoot, "app", "src", "main", "res", "drawable", "ic_stat_meshagent.xml"), "utf8"),
      readAndroidSrc("ic_stat_meshagent.xml"),
    );

    const manifestAfter = readFileSync(res.manifestPath, "utf8");
    const gradleAfter = readFileSync(res.buildGradlePath, "utf8");
    assert.match(manifestAfter, /android:launchMode="singleTask"/);
    assert.match(gradleAfter, /MESH_SKIP_GRADLE_RUST_BUILD/);

    // 二次执行完全幂等。
    applyAndroidPatches(genRoot);
    assert.equal(readFileSync(res.manifestPath, "utf8"), manifestAfter);
    assert.equal(readFileSync(res.buildGradlePath, "utf8"), gradleAfter);
  });

  withTempDir((missingManifestRoot) => {
    setupFakeGenRoot(missingManifestRoot, { manifest: null });
    assert.throws(() => applyAndroidPatches(missingManifestRoot), /找不到.*AndroidManifest\.xml/);
  });

  withTempDir((missingGradleRoot) => {
    setupFakeGenRoot(missingGradleRoot, { gradle: null });
    assert.throws(() => applyAndroidPatches(missingGradleRoot), /找不到.*build\.gradle\.kts/);
  });

  withTempDir((root) => {
    const genRoot = path.join(root, "gen");
    const badSrcDir = path.join(root, "bad-src");
    setupFakeGenRoot(genRoot);
    mkdirSync(badSrcDir, { recursive: true });
    writeFileSync(path.join(badSrcDir, "apk_update_paths.xml"), "<paths />");
    writeFileSync(path.join(badSrcDir, "ic_stat_meshagent.xml"), "<vector />");
    writeFileSync(path.join(badSrcDir, "Helper.kt"), "package dev.meshagent.mobile\n");
    assert.throws(() => applyAndroidPatches(genRoot, { srcDir: badSrcDir }), /缺少入口文件 MainActivity\.kt/);
    // 补上入口与自定义 .kt 后，应自动扫描复制新文件而非依赖硬编码白名单，并清理已删除的旧 .kt。
    writeFileSync(path.join(badSrcDir, "MainActivity.kt"), "package dev.meshagent.mobile\n");
    const pkgDir = path.join(genRoot, "app", "src", "main", "java", "dev", "meshagent", "mobile");
    mkdirSync(pkgDir, { recursive: true });
    writeFileSync(path.join(pkgDir, "DeletedLegacy.kt"), "package dev.meshagent.mobile\n");
    writeFileSync(path.join(pkgDir, "README.txt"), "keep non-kt\n");
    const customRes = applyAndroidPatches(genRoot, { srcDir: badSrcDir });
    assert.deepEqual(readdirSync(customRes.pkgDir).filter((name) => name.endsWith(".kt")).sort(), ["Helper.kt", "MainActivity.kt"]);
    assert.equal(readFileSync(path.join(customRes.pkgDir, "README.txt"), "utf8"), "keep non-kt\n");
  });
});

test("Android 原生入口、保活代次、网络监听、分片保存与恢复安装源码满足关键不变量", () => {
  // 注释剥离不得误伤字符串中的 URL，且必须清掉行/块注释中的伪代码。
  assert.equal(
    stripKotlinComments(
      'val u = "https://tauri.localhost" // callback !== this\n/* runOnUiThreadBlocking(activity, */\nval ok = true',
    ),
    'val u = "https://tauri.localhost" \n\nval ok = true',
  );

  const mainActivity = readAndroidKotlinCode("MainActivity.kt");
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
  assert.match(
    mainActivity,
    /if \(!isMainFrame\) return@addWebMessageListener/,
  );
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
  const detach = mainActivity.slice(mainActivity.indexOf("private fun detachWebView()"),mainActivity.indexOf("override fun onDestroy()"));
  assert.match(detach,/meshBridgeDispatcher\?\.destroy\(\)[\s\S]*meshUpdater\?\.destroy\(\)[\s\S]*meshHost\?\.destroy\(\)/);
  assert.match(detach,/meshPluginsReady = false/);
  for (const entry of ["handleRendererProcessGone", "onWebViewCreate", "onDestroy"]) {
    assert.match(mainActivity.split("fun "+entry+"(")[1].split("\n    }")[0], /detachWebView\(\)/);
  }
  assert.match(mainActivity,/meshWebView !== webView\) return@post\s*wrapWebViewClients\(webView\)\s*meshPluginsReady = true/);
  assert.match(mainActivity, /KeepAliveService\.refreshNotification/);
  assert.match(mainActivity, /mesh-host-resume/);
  assert.match(mainActivity, /setRendererPriorityPolicy\(priority, false\)/);
  assert.match(mainActivity, /WebView\.RENDERER_PRIORITY_IMPORTANT/);
  assert.match(mainActivity, /WebView\.RENDERER_PRIORITY_BOUND/);
  assert.match(mainActivity, /webView\.invalidate\(\)/);
  assert.match(mainActivity, /webView\.requestLayout\(\)/);
  assert.match(
    mainActivity,
    /@Volatile private var meshPluginLoadedOnce = false/,
  );
  assert.match(mainActivity, /captureNotificationIntent/);
  assert.match(mainActivity, /extractTapNotifyId/);
  assert.match(mainActivity, /clearNotificationExtras/);
  assert.match(mainActivity, /candidate\.putExtra\(NOTIF_OBJ_EXTRA,/);
  assert.match(mainActivity, /getStringExtra\(NOTIF_ACTION_EXTRA\)\s*==\s*"tap"/);
  assert.match(mainActivity, /FIRST_ALERT_NOTIFICATION_ID = 50_000/);
  assert.match(mainActivity, /meshStalePurgedOnce\.compareAndSet\(false, true\)/);
  assert.match(mainActivity, /purgeStaleAlertNotifications\(\)/);
  assert.match(mainActivity, /nm\.activeNotifications/);
  assert.match(mainActivity, /if \(notifId == null\) \{\s*clearNotificationExtras\(candidate\)\s*return false\s*\}/);
  assert.match(mainActivity, /it >= FIRST_ALERT_NOTIFICATION_ID/);
  assert.match(mainActivity, /candidate\.replaceExtras\(null as Bundle\?\)/);

  const mobileCaps = JSON.parse(
    readFileSync(path.join(ANDROID_SRC_DIR, "../src-tauri/capabilities/default.json"), "utf8"),
  );
  assert.deepEqual(mobileCaps.permissions, ["core:event:allow-listen", "core:event:allow-unlisten"]);

  const keepAlive = readAndroidKotlinCode("KeepAliveService.kt");
  assert.doesNotMatch(keepAlive, /ACTION_STOP/);
  assert.doesNotMatch(keepAlive, /Build\.VERSION_CODES\.N/);
  assert.doesNotMatch(keepAlive, /internal object DefaultNetworkMonitor/);
  assert.match(keepAlive, /File\(ctx\.dataDir, NET_WAKE_SOCK_NAME\)/);
  assert.doesNotMatch(keepAlive, /ctx\.cacheDir|ctx\.filesDir/);
  assert.match(keepAlive, /Log\.w\(TAG,/);
  assert.match(keepAlive, /ServiceCompat\.STOP_FOREGROUND_REMOVE/);
  assert.match(keepAlive, /stopSelf\(/);
  assert.match(keepAlive, /stateGeneration/);
  assert.doesNotMatch(keepAlive, /fun updateKeepAlive\(/);
  // 校验在途前台服务代次追踪：旧实例 onDestroy 不得误清更新代次的 inFlightGeneration。
  assert.match(keepAlive, /private var inFlightGeneration: Long\? = null/);
  assert.match(keepAlive, /private var instanceGeneration = 0L/);
  assert.match(keepAlive, /if \(inFlightGeneration != null\) \{\s*return\s*\}/);
  assert.match(
    keepAlive,
    /ContextCompat\.startForegroundService\(appCtx, intent\)\s*inFlightGeneration = generation/,
  );
  assert.match(
    keepAlive,
    /if \(inFlightGeneration == null\) \{\s*try \{\s*appCtx\.stopService\(/,
  );
  assert.match(
    keepAlive,
    /instanceGeneration = inFlightGeneration \?: stateGeneration/,
  );
  assert.match(
    keepAlive,
    /if \(intent == null\) \{\s*val currentInFlight = inFlightGeneration\s*if \(currentInFlight != null && instanceGeneration >= currentInFlight\) \{\s*inFlightGeneration = null\s*\}\s*stopForegroundAndSelf\(startId\)/,
  );
  assert.match(
    keepAlive,
    /val currentInFlight = inFlightGeneration\s*if \(currentInFlight != null && intentGen >= currentInFlight\) \{\s*inFlightGeneration = null\s*\}/,
  );
  assert.match(
    keepAlive,
    /val currentInFlight = inFlightGeneration\s*if \(currentInFlight != null && instanceGeneration >= currentInFlight\) \{\s*inFlightGeneration = null\s*\}/,
  );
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
  assert.match(
    keepAlive,
    /networkMonitorHeld = DefaultNetworkMonitor\.acquire\(this\)/,
  );
  assert.match(keepAlive, /DefaultNetworkMonitor\.release\(\)/);

  const netMonitor = readAndroidKotlinCode("DefaultNetworkMonitor.kt");
  assert.match(netMonitor, /internal object DefaultNetworkMonitor/);
  assert.match(netMonitor, /fun acquire\(context: Context\): Boolean/);
  assert.doesNotMatch(netMonitor, /Build\.VERSION_CODES\.N/);
  assert.match(netMonitor, /private var refCount = 0/);
  assert.match(netMonitor, /private var lastValidated = false/);
  assert.match(netMonitor, /NetworkCapabilities\.NET_CAPABILITY_VALIDATED/);
  assert.match(netMonitor, /val becameValidated = validated && !lastValidated/);
  assert.match(netMonitor, /registerDefaultNetworkCallback/);
  assert.match(netMonitor, /unregisterNetworkCallback/);
  assert.match(
    netMonitor,
    /val active = cm\.activeNetwork[\s\S]+lastNetworkHandle = active\?\.networkHandle[\s\S]+lastValidated =[\s\S]+NET_CAPABILITY_VALIDATED[\s\S]+registerDefaultNetworkCallback/,
  );
  assert.equal(netMonitor.match(/callback !== this/g)?.length, 4);
  assert.match(netMonitor, /override fun onAvailable\(/);
  assert.match(netMonitor, /override fun onLost\(/);
  assert.match(netMonitor, /override fun onLinkPropertiesChanged\(/);
  assert.match(netMonitor, /override fun onCapabilitiesChanged\(/);
  assert.match(netMonitor, /ACTION_WIFI_AP_STATE_CHANGED/);
  assert.match(netMonitor, /TRANSPORT_WIFI/);
  assert.match(netMonitor, /TRANSPORT_CELLULAR/);
  assert.match(
    netMonitor,
    /catch \(_: Exception\) \{\s*callback = null\s*lastNetworkHandle = null\s*lastTransportMask = 0\s*lastValidated = false\s*lastLinkFingerprint = null\s*false\s*\}/,
  );

  const hostBridge = readAndroidKotlinCode("AndroidHostBridge.kt");
  assert.doesNotMatch(hostBridge, /@JavascriptInterface/);
  assert.doesNotMatch(hostBridge, /fun updateKeepAlive\(/);
  assert.doesNotMatch(hostBridge, /Build\.VERSION_CODES\.M/);
  assert.match(
    hostBridge,
    /private val fileSaver = AndroidFileSaver\(activity\)/,
  );
  assert.match(
    hostBridge,
    /fun currentSavesGeneration\(\): Long = fileSaver\.currentGeneration\(\)/,
  );
  assert.match(
    hostBridge,
    /fun beginSaveFile\(rawName: String\?, rawMime: String\?, expectedEpoch: Long\): String =\s*fileSaver\.beginSave\(rawName, rawMime, expectedEpoch\)/,
  );
  assert.match(
    hostBridge,
    /fun abortAllSaveFiles\(\) = fileSaver\.abortAll\(\)/,
  );
  assert.match(
    hostBridge,
    /fun destroy\(\)[\s\S]+DefaultNetworkMonitor\.release\(\)[\s\S]+KeepAliveService\.unbindWebView\(webView\)[\s\S]+fileSaver\.destroy\(\)/,
  );
  assert.match(hostBridge, /parsed\.userInfo != null/);
  assert.match(hostBridge, /scheme != "https" && scheme != "http"/);
  assert.match(hostBridge, /fun startNetworkMonitor\(\)/);
  assert.match(hostBridge, /KeepAliveService\.bindWebView\(webView\)/);
  assert.match(
    hostBridge,
    /if \(!DefaultNetworkMonitor\.acquire\(activity\)\) \{\s*networkMonitorHeld\.set\(false\)\s*\}/,
  );
  assert.match(hostBridge, /internal fun <T> runOnUiThreadBlocking\(/);
  assert.match(hostBridge, /activity\.isFinishing \|\| activity\.isDestroyed/);
  assert.match(hostBridge, /Looper\.myLooper\(\) == Looper\.getMainLooper\(\)/);
  assert.match(hostBridge, /activity\.runOnUiThread/);
  assert.match(hostBridge, /FutureTask<T>/);
  assert.match(hostBridge, /task\.get\(timeoutMs, TimeUnit\.MILLISECONDS\)/);
  assert.match(hostBridge, /Thread\.currentThread\(\)\.interrupt\(\)/);
  assert.match(
    hostBridge,
    /fun copyText\(text: String\?\): Boolean[\s\S]+runOnUiThreadBlocking\(activity, COPY_TIMEOUT_MS,/,
  );

  const fileSaver = readAndroidKotlinCode("AndroidFileSaver.kt");
  assert.match(fileSaver, /internal class AndroidFileSaver/);
  assert.doesNotMatch(fileSaver, /@JavascriptInterface/);
  assert.doesNotMatch(
    fileSaver,
    /@Synchronized\s+fun (beginSave|writeChunk|finishSave|abortSave)/,
  );
  assert.match(fileSaver, /private val savesLock = Any\(\)/);
  assert.match(fileSaver, /val ioLock: Any = Any\(\)/);
  assert.match(fileSaver, /isDaemon = true/);
  assert.match(fileSaver, /fun currentGeneration\(\): Long/);
  assert.match(
    fileSaver,
    /fun beginSave\(rawName: String\?, rawMime: String\?, expectedEpoch: Long\): String[\s\S]+if \(destroyed\) return "err:页面已关闭"[\s\S]+savesGeneration != expectedEpoch[\s\S]+when \{\s*destroyed -> "err:页面已关闭"/,
  );
  assert.match(fileSaver, /fun abortAll\(\)/);
  assert.match(
    fileSaver,
    /fun destroy\(\) \{\s*val drained = synchronized\(savesLock\) \{\s*if \(destroyed\) return\s*destroyed = true\s*savesGeneration \+= 1\s*pendingSaves\.values\.toList\(\)\.also \{ pendingSaves\.clear\(\) \}\s*\}\s*dispatchCleanup\(drained\)\s*\}/,
  );
  assert.match(
    fileSaver,
    /saveCleanup\.execute \{\s*for \(entry in drained\) cleanupPendingSave\(entry\)/,
  );
  assert.match(fileSaver, /SAFE_MIME_REGEX/);
  assert.match(fileSaver, /MAX_NAME_BYTES = 240/);
  assert.match(fileSaver, /truncateUtf8/);
  assert.match(fileSaver, /truncateUtf8\([\s\S]*?\)\.trimEnd \{ it == '\.' \|\| it\.isWhitespace\(\) \}/);
  assert.match(fileSaver, /resolver\.insert\(MediaStore\.Downloads\.EXTERNAL_CONTENT_URI, values\)/);
  assert.match(fileSaver, /MediaStore\.Downloads\.IS_PENDING/);

  const dispatcher = readAndroidKotlinCode("AndroidBridgeDispatcher.kt");
  assert.doesNotMatch(dispatcher, /@JavascriptInterface/);
  assert.match(dispatcher, /JavaScriptReplyProxy/);
  assert.match(dispatcher, /isDaemon = true/);
  assert.match(dispatcher, /"abortAllSaveFiles"/);
  assert.match(
    dispatcher,
    /val expectedEpoch = host\.currentSavesGeneration\(\)[\s\S]+runAsync\(id, replyProxy\)[\s\S]+host\.beginSaveFile\(fileName, mimeType, expectedEpoch\)/,
  );
  assert.match(dispatcher, /"installLocalApk"/);

  const apkUpdater = readAndroidKotlinCode("ApkUpdater.kt");
  assert.doesNotMatch(apkUpdater, /@JavascriptInterface/);
  assert.equal(
    apkUpdater.match(/runOnUiThreadBlocking\(activity,/g)?.length,
    2,
  );
  assert.match(apkUpdater, /endsWith\("\.apk"\)/);
  const savePendingBlock = apkUpdater.slice(
    apkUpdater.indexOf("private fun savePendingApk("),
    apkUpdater.indexOf("private fun loadPendingApk("),
  );
  assert.match(savePendingBlock, /\.commit\(\)/);
  assert.doesNotMatch(savePendingBlock, /\.apply\(\)/);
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
      resumeBlock.indexOf("savePendingApk(null)") > resumeBlock.indexOf("!canInstallPackages()") &&
      resumeBlock.indexOf("savePendingApk(null)") < resumeBlock.indexOf("worker.execute"),
    "onHostResume 仅在拒绝授权时提前清理安装路径",
  );
});
