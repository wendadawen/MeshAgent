import { patchBuildGradleKts } from "./patch-android-manifest.mjs";
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const source = (name) => readFileSync(new URL("../android-src/" + name + ".kt", import.meta.url), "utf8");
const activity = source("MainActivity");

test("主窗口和重建窗口都能订阅事件", () => {
  const caps = JSON.parse(readFileSync(new URL("../src-tauri/capabilities/default.json", import.meta.url)));
  assert.deepEqual(caps.windows, ["main", "main-*"]);
  assert.deepEqual(caps.permissions, ["core:event:allow-listen", "core:event:allow-unlisten"]);
});

test("渲染连续失败时限制自动重试，保留手动恢复并取消旧窗口任务", () => {
  assert.match(activity, /rendererFailures <= MAX_RENDERER_RETRIES/);
  assert.match(activity, /setOnClickListener[\s\S]*recreate\(\)/);
  assert.match(activity, /override fun onDestroy[\s\S]*removeCallbacks\(recoverRenderer\)/);
});

test("先提取启动通知，再清理旧卡片，恢复时最新点击优先", () => {
  const create = activity.slice(
    activity.indexOf("override fun onCreate("),
    activity.indexOf("override fun onSaveInstanceState"),
  );
  assert.match(create, /extractTapNotifyId\(intent\)\s*\?: savedInstanceState/);
  assert.match(create, /buildSyntheticTapIntent[\s\S]*purgeStaleAlertNotifications/);
  assert.match(
    create,
    /meshStalePurgedOnce\.compareAndSet[\s\S]*File\(dataDir, "notify-launch-id"\)[\s\S]*launchFile\.delete\(\)[\s\S]*launchFile\.writeText\(launchId\.toString\(\)\)[\s\S]*purgeStaleAlertNotifications\(\)[\s\S]*super\.onCreate/,
  );
  assert.doesNotMatch(create, /getStringExtra|hubId|sessionId/);
});

test("热点关闭和共享接口清空也唤醒，粘性广播只初始化", () => {
  const monitor = source("DefaultNetworkMonitor");
  assert.match(monitor, /WIFI_AP_STATE_DISABLED = 11/);
  assert.match(monitor, /!isInitialStickyBroadcast/);
  assert.doesNotMatch(monitor, /changed && active\.isNotEmpty/);
  assert.match(
    monitor,
    /onLost[\s\S]*notifyNetworkChanged\(appCtx\)[\s\S]*override fun onLinkPropertiesChanged/,
  );
});

test("最低系统支持公共下载目录，删除私有目录回退", () => {
  const config = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url)));
  assert.equal(config.bundle.android.minSdkVersion, 29);
  const oldProject = "android { defaultConfig {\n minSdk = 24\n } buildTypes { release { isMinifyEnabled = true } } }";
  const patched = patchBuildGradleKts(oldProject);
  assert.ok(patched.includes("minSdk = " + config.bundle.android.minSdkVersion));
  assert.equal(patchBuildGradleKts(patched), patched);
  const saver = source("AndroidFileSaver");
  assert.doesNotMatch(saver, /getExternalFilesDir|filesDir|\.part/);
  assert.match(saver, /MediaStore\.Downloads\.RELATIVE_PATH, Environment\.DIRECTORY_DOWNLOADS/);
});

test("授权后按原路径提交，超时不再启动排队中的安装操作", () => {
  const apk = source("ApkUpdater");
  assert.match(apk, /loadPendingApk\(\) != pending/);
  assert.match(apk, /activity\.startActivity\(intent\)\s*savePendingApk\(null\)/);
  assert.match(source("AndroidHostBridge"), /task\.cancel\(false\)/);
});

test("系统关闭应用或默认通知渠道后能进入系统设置", () => {
  const bridge = source("AndroidBridgeDispatcher");
  const host = source("AndroidHostBridge");
  assert.match(bridge, /"notificationsEnabled"/);
  assert.match(bridge, /"openNotificationSettings"/);
  assert.match(host, /areNotificationsEnabled\(\)/);
  assert.match(host, /getNotificationChannel\("default"\)/);
  assert.match(host, /Settings.ACTION_APP_NOTIFICATION_SETTINGS/);
  assert.match(host, /POST_NOTIFICATIONS\), REQ_NOTIFICATIONS\)\s*permPrefs/);
});
