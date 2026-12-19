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
    "MainActivity.kt",
    "ApkUpdateFileProvider.kt",
    "AndroidBridgeDispatcher.kt",
    "AndroidHostBridge.kt",
    "KeepAliveService.kt",
    "ApkUpdater.kt",
  ]) {
    copyFileIfChanged(path.join(srcDir, name), path.join(pkgDir, name));
  }
  const mainActivityPath = path.join(pkgDir, "MainActivity.kt");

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
