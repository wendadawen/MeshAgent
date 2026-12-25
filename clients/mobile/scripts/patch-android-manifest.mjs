// 在 `tauri android init` 生成原生工程后，注入权限、安全区、返回键、扫码与自动更新桥接。

import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  unlinkSync,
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

const SKIP_DUP_RUST_START = "// MESHAGENT_SKIP_DUP_RUST";
const SKIP_DUP_RUST_END = "// MESHAGENT_SKIP_DUP_RUST_END";
const SKIP_DUP_RUST_START_RE = /^\/\/ MESHAGENT_SKIP_DUP_RUST\r?$/m;
const SKIP_DUP_RUST_END_RE = /^\/\/ MESHAGENT_SKIP_DUP_RUST_END\r?$/m;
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

function upsertTagAttr(tag, tagName, attr, value, indent) {
  const escaped = attr.replace(":", "\\:");
  const pattern = new RegExp(`${escaped}="[^"]*"`);
  if (pattern.test(tag)) {
    return tag.replace(pattern, `${attr}="${value}"`);
  }
  return tag.replace(`<${tagName}`, `<${tagName}\n${indent}${attr}="${value}"`);
}

export function patchManifestXml(rawXml) {
  let xml = rawXml;
  const applicationRe = /<application\b[^>]*>/s;
  if (!applicationRe.test(xml) || !xml.includes("</application>")) {
    throw new Error(
      "patch-android-manifest: AndroidManifest.xml 缺少 <application> 标签",
    );
  }
  const additions = REQUIRED_PERMISSIONS.filter((line) => !xml.includes(line));
  if (additions.length > 0) {
    const inserted = additions.map((line) => `    ${line}`).join("\n");
    xml = xml.replace("<application", `${inserted}\n    <application`);
  }
  xml = xml.replace(applicationRe, (tag) => {
    let next = upsertTagAttr(tag, "application", "android:allowBackup", "false", "        ");
    next = upsertTagAttr(next, "application", "android:fullBackupContent", "false", "        ");
    return next;
  });
  const mainActivityRe = /<activity\b[^>]*android:name="\.MainActivity"[^>]*>/s;
  if (!mainActivityRe.test(xml)) {
    throw new Error(
      'patch-android-manifest: AndroidManifest.xml 缺少 android:name=".MainActivity" 的 <activity> 标签',
    );
  }
  xml = xml.replace(mainActivityRe, (tag) => {
    let next = upsertTagAttr(
      tag,
      "activity",
      "android:windowSoftInputMode",
      "adjustResize",
      "            ",
    );
    next = upsertTagAttr(next, "activity", "android:launchMode", "singleTop", "            ");
    return next;
  });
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

export function patchBuildGradleKts(rawSource) {
  // 业务逻辑全部在 Rust 与 WebView 中，默认关闭 R8 全量字节码裁剪（节省约 40-50s），需要时可通过 MESH_ANDROID_MINIFY=1 开启。
  const optimizationRe = /optimization\s*\{\s*enable\s*=\s*true\s*\}/;
  let source = rawSource;
  if (optimizationRe.test(source)) {
    source = source.replace(
      optimizationRe,
      `optimization {\n               enable = ${RELEASE_MINIFY_EXPR}\n            }`,
    );
  } else if (!source.includes(RELEASE_MINIFY_EXPR)) {
    throw new Error(
      "patch-android-manifest: build.gradle.kts 缺少预期的 optimization { enable = true } 配置块",
    );
  }
  const startMatch = SKIP_DUP_RUST_START_RE.exec(source);
  const endMatch = SKIP_DUP_RUST_END_RE.exec(source);
  if (startMatch && endMatch && endMatch.index > startMatch.index) {
    return (
      source.slice(0, startMatch.index) +
      SKIP_DUP_RUST_BLOCK +
      source.slice(endMatch.index + endMatch[0].length)
    );
  }
  if (startMatch || endMatch) {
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
  const kotlinFiles = readdirSync(srcDir)
    .filter((name) => name.endsWith(".kt"))
    .sort();
  if (!kotlinFiles.includes("MainActivity.kt")) {
    throw new Error(
      `patch-android-manifest: ${srcDir} 缺少入口文件 MainActivity.kt`,
    );
  }
  const expectedKotlin = new Set(kotlinFiles);
  for (const existing of readdirSync(pkgDir)) {
    if (existing.endsWith(".kt") && !expectedKotlin.has(existing)) {
      unlinkSync(path.join(pkgDir, existing));
    }
  }
  for (const name of kotlinFiles) {
    copyFileIfChanged(path.join(srcDir, name), path.join(pkgDir, name));
  }
  const mainActivityPath = path.join(pkgDir, "MainActivity.kt");

  const buildGradlePath = path.join(androidGenRoot, "app", "build.gradle.kts");
  if (!existsSync(buildGradlePath)) {
    throw new Error(`patch-android-manifest: 找不到 ${buildGradlePath}`);
  }
  writeTextIfChanged(
    buildGradlePath,
    patchBuildGradleKts(readFileSync(buildGradlePath, "utf8")),
  );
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
