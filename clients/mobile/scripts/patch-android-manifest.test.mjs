// 验证 Android 清单与 MainActivity 注入脚本的幂等性与完整性。

import assert from "node:assert/strict";
import test from "node:test";
import { patchMainActivityKt, patchManifestXml } from "./patch-android-manifest.mjs";

const SAMPLE_MANIFEST = `<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <application android:label="MeshAgent">
        <activity android:name=".MainActivity" android:exported="true" />
    </application>
</manifest>`;

test("patchManifestXml 注入权限、adjustResize、singleTop 与 FileProvider 且幂等", () => {
  const once = patchManifestXml(SAMPLE_MANIFEST);
  assert.match(once, /android\.permission\.CAMERA/);
  assert.match(once, /android\.permission\.REQUEST_INSTALL_PACKAGES/);
  assert.match(once, /android\.permission\.FOREGROUND_SERVICE_REMOTE_MESSAGING/);
  assert.match(once, /android\.permission\.POST_NOTIFICATIONS/);
  assert.match(once, /android\.permission\.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS/);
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
  const raw = "package dev.meshagent.mobile\n\nclass MainActivity : TauriActivity()\n";
  const once = patchMainActivityKt(raw);
  assert.match(once, /import android\.content\.Intent/);
  assert.doesNotMatch(once, /override fun onCreate/);
  assert.match(once, /fitPageToVisibleArea/);
  assert.match(once, /__meshHandleBack/);
  assert.match(once, /MeshAndroidUpdater/);
  assert.match(once, /MeshAndroidHost/);
  assert.match(once, /meshHost\?\.destroy\(\)/);
  assert.match(once, /KeepAliveService\.refreshNotification/);
  assert.match(once, /mesh-host-resume/);
  assert.match(once, /override fun onNewIntent\(intent: Intent\)/);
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
