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

test("patchManifestXml 注入权限、adjustResize 与 FileProvider 且幂等", () => {
  const once = patchManifestXml(SAMPLE_MANIFEST);
  assert.match(once, /android\.permission\.CAMERA/);
  assert.match(once, /android\.permission\.REQUEST_INSTALL_PACKAGES/);
  assert.match(once, /android\.permission\.FOREGROUND_SERVICE_REMOTE_MESSAGING/);
  assert.match(once, /android\.permission\.POST_NOTIFICATIONS/);
  assert.match(once, /android\.permission\.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS/);
  assert.match(once, /android:windowSoftInputMode="adjustResize"/);
  assert.match(once, /android:name="\.ApkUpdateFileProvider"/);
  assert.match(once, /android:name="\.KeepAliveService"/);
  assert.equal(patchManifestXml(once), once);
});

test("patchMainActivityKt 注入安全区、返回键、更新器与权限桥接且幂等", () => {
  const raw = "package dev.meshagent.mobile\n\nclass MainActivity : TauriActivity()\n";
  const once = patchMainActivityKt(raw);
  assert.match(once, /fitPageToVisibleArea/);
  assert.match(once, /__meshHandleBack/);
  assert.match(once, /MeshAndroidUpdater/);
  assert.match(once, /MeshAndroidHost/);
  assert.match(once, /meshHost\?\.destroy\(\)/);
  assert.match(once, /KeepAliveService\.refreshNotification/);
  assert.match(once, /mesh-host-resume/);
  assert.equal(patchMainActivityKt(once), once);
});
