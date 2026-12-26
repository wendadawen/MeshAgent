// 补充验证 Android 清单与 Gradle 补丁的边界安全：引号属性值、tools:node=remove、dataExtractionRules、release 块隔离与软链防护。

import assert from "node:assert/strict";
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
import {
  applyAndroidPatches,
  patchBuildGradleKts,
  patchManifestXml,
} from "./patch-android-manifest.mjs";

function withTempDir(fn) {
  const dir = mkdtempSync(path.join(tmpdir(), "mesh-android-edge-"));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function setupFakeGen(root, manifest, gradle) {
  const mainDir = path.join(root, "app", "src", "main");
  mkdirSync(mainDir, { recursive: true });
  writeFileSync(path.join(mainDir, "AndroidManifest.xml"), manifest);
  writeFileSync(path.join(root, "app", "build.gradle.kts"), gradle);
  return mainDir;
}

function setupFakeSrc(root) {
  const srcDir = path.join(root, "src");
  mkdirSync(srcDir, { recursive: true });
  writeFileSync(path.join(srcDir, "apk_update_paths.xml"), "<paths />\n");
  writeFileSync(path.join(srcDir, "ic_stat_meshagent.xml"), "<vector />\n");
  writeFileSync(path.join(srcDir, "MainActivity.kt"), "package dev.meshagent.mobile\n");
  return srcDir;
}

test("V50-728: 属性值内含伪 </application> 或伪权限标签时不得破坏 XML 或漏注", () => {
  const tricky = `<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <meta-data android:name="trap1" android:value='<uses-permission android:name="android.permission.CAMERA" />' />
    <application android:label="MeshAgent">
        <meta-data android:name="trap2" android:value="</application>" />
        <meta-data android:name="trap3" android:value='<service android:name=".KeepAliveService" />' />
        <activity android:name=".MainActivity" android:exported="true" />
    </application>
</manifest>`;
  const patched = patchManifestXml(tricky);
  // 属性值保持原样未被注入
  assert.match(patched, /android:value="<\/application>"/);
  assert.match(patched, /android:value='<uses-permission android:name="android\.permission\.CAMERA" \/>'/);
  assert.match(patched, /android:value='<service android:name="\.KeepAliveService" \/>'/);
  // 真实标签必须被正确注入在 <application> 闭合标签前及根级
  const strippedAttr = patched.replace(/android:value="[^"]*"|android:value='[^']*'/g, 'android:value=""');
  assert.equal(strippedAttr.match(/android\.permission\.CAMERA/g)?.length, 1);
  assert.equal(strippedAttr.match(/android:name="\.KeepAliveService"/g)?.length, 1);
  assert.equal(strippedAttr.match(/android:name="\.ApkUpdateFileProvider"/g)?.length, 1);
  assert.ok(strippedAttr.indexOf(".KeepAliveService") < strippedAttr.lastIndexOf("</application>"));
  assert.equal(patchManifestXml(patched), patched);
});

test("V50-340 & V50-1000: 注入 dataExtractionRules 且遇 tools:node=remove 补回必需权限与组件", () => {
  const xml = `<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android" xmlns:tools="http://schemas.android.com/tools">
    <uses-permission android:name="android.permission.CAMERA" tools:node="remove" />
    <uses-permission android:name="android.permission.POST_NOTIFICATIONS" tools:node="removeAll" />
    <application android:label="MeshAgent">
        <activity android:name=".MainActivity" android:exported="true" />
        <service android:name=".KeepAliveService" tools:node="remove" />
    </application>
</manifest>`;
  const patched = patchManifestXml(xml);
  assert.match(patched, /android:dataExtractionRules="@xml\/data_extraction_rules"/);
  assert.doesNotMatch(patched, /tools:node="remove"/);
  assert.doesNotMatch(patched, /tools:node="removeAll"/);
  assert.equal(patched.match(/android\.permission\.CAMERA/g)?.length, 1);
  assert.equal(patched.match(/android\.permission\.POST_NOTIFICATIONS/g)?.length, 1);
  assert.equal(patched.match(/android:name="\.KeepAliveService"/g)?.length, 1);
  assert.match(patched, /android:foregroundServiceType="remoteMessaging"/);
  assert.equal(patchManifestXml(patched), patched);
});

test("V50-180: patchBuildGradleKts 剥离注释、限定 release 块并兼容 isMinifyEnabled = true", () => {
  const withCommentAndDebug = `android {
    buildTypes {
        debug {
            // 调试块伪配置不应劫持 release 替换
            optimization {
               enable = true
            }
        }
        /* optimization { enable = true } */
        getByName("release") {
            optimization {
               enable = true
            }
        }
    }
}
`;
  const out = patchBuildGradleKts(withCommentAndDebug);
  // debug 块保持原样，release 块被替换为环境变量表达式
  assert.match(out, /debug\s*\{[\s\S]*?enable = true[\s\S]*?\}\s*\/\*[\s\S]*?getByName\("release"\)\s*\{[\s\S]*?MESH_ANDROID_MINIFY/);
  assert.equal(patchBuildGradleKts(out), out);

  const legacyMinify = `android {
    buildTypes {
        release {
            isMinifyEnabled = true
        }
    }
}
`;
  const outLegacy = patchBuildGradleKts(legacyMinify);
  assert.match(outLegacy, /isMinifyEnabled = providers\.environmentVariable\("MESH_ANDROID_MINIFY"\)\.orNull == "1"/);
  assert.doesNotMatch(outLegacy, /isMinifyEnabled = true/);
  assert.equal(patchBuildGradleKts(outLegacy), outLegacy);

  // release 块缺失时不得被注释或 debug 块骗过
  const onlyDebug = `android {
    buildTypes {
        debug {
            optimization { enable = true }
        }
        release {
            // optimization { enable = true }
        }
    }
}
`;
  assert.throws(() => patchBuildGradleKts(onlyDebug), /release 块缺少预期的/);
});

test("V50-730 & V50-340: applyAndroidPatches 拒绝软链目标、忽略 .kt 目录并生成 data_extraction_rules.xml", () => {
  const manifest = `<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application><activity android:name=".MainActivity" /></application></manifest>`;
  const gradle = `android { buildTypes { release { isMinifyEnabled = true } } }`;

  // 正常路径应生成 data_extraction_rules.xml 并忽略 Sub.kt 目录
  withTempDir((root) => {
    const gen = path.join(root, "gen");
    const src = setupFakeSrc(root);
    mkdirSync(path.join(src, "Sub.kt"), { recursive: true });
    const mainDir = setupFakeGen(gen, manifest, gradle);
    const pkgDir = path.join(mainDir, "java", "dev", "meshagent", "mobile");
    mkdirSync(path.join(pkgDir, "OldDir.kt"), { recursive: true });
    const res = applyAndroidPatches(gen, { srcDir: src });
    const rulesPath = path.join(res.xmlDir, "data_extraction_rules.xml");
    assert.equal(existsSync(rulesPath), true);
    const rules = readFileSync(rulesPath, "utf8");
    assert.match(rules, /<device-transfer>/);
    assert.match(rules, /<cloud-backup>/);
    assert.ok(readdirSync(res.pkgDir).includes("MainActivity.kt"));
    assert.ok(readdirSync(res.pkgDir).includes("OldDir.kt"));
  });

  // AndroidManifest.xml 为软链时必须拒绝覆写外部文件
  withTempDir((root) => {
    const gen = path.join(root, "gen");
    const src = setupFakeSrc(root);
    const outside = path.join(root, "outside.xml");
    writeFileSync(outside, "DO_NOT_TOUCH");
    const mainDir = setupFakeGen(gen, manifest, gradle);
    rmSync(path.join(mainDir, "AndroidManifest.xml"));
    symlinkSync(outside, path.join(mainDir, "AndroidManifest.xml"));
    assert.throws(() => applyAndroidPatches(gen, { srcDir: src }), /拒绝跟随软链/);
    assert.equal(readFileSync(outside, "utf8"), "DO_NOT_TOUCH");
  });

  // MainActivity.kt 为悬空软链时同样拒绝创建外部目标文件
  withTempDir((root) => {
    const gen = path.join(root, "gen");
    const src = setupFakeSrc(root);
    const outside = path.join(root, "pwned.kt");
    const mainDir = setupFakeGen(gen, manifest, gradle);
    const pkgDir = path.join(mainDir, "java", "dev", "meshagent", "mobile");
    mkdirSync(pkgDir, { recursive: true });
    symlinkSync(outside, path.join(pkgDir, "MainActivity.kt"));
    assert.throws(() => applyAndroidPatches(gen, { srcDir: src }), /拒绝跟随软链/);
    assert.equal(existsSync(outside), false);
  });
});
