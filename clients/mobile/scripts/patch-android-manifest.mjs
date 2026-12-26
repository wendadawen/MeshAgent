// 在 `tauri android init` 生成原生工程后，注入权限、安全区、返回键、扫码与自动更新桥接。

import {
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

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
  {
    tag: "uses-permission",
    name: "android.permission.INTERNET",
    xml: '<uses-permission android:name="android.permission.INTERNET" />',
  },
  {
    tag: "uses-permission",
    name: "android.permission.ACCESS_NETWORK_STATE",
    xml: '<uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />',
  },
  {
    tag: "uses-permission",
    name: "android.permission.CAMERA",
    xml: '<uses-permission android:name="android.permission.CAMERA" />',
  },
  {
    tag: "uses-feature",
    name: "android.hardware.camera",
    xml: '<uses-feature android:name="android.hardware.camera" android:required="false" />',
  },
  {
    tag: "uses-permission",
    name: "android.permission.REQUEST_INSTALL_PACKAGES",
    xml: '<uses-permission android:name="android.permission.REQUEST_INSTALL_PACKAGES" />',
  },
  {
    tag: "uses-permission",
    name: "android.permission.FOREGROUND_SERVICE",
    xml: '<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />',
  },
  {
    tag: "uses-permission",
    name: "android.permission.FOREGROUND_SERVICE_REMOTE_MESSAGING",
    xml: '<uses-permission android:name="android.permission.FOREGROUND_SERVICE_REMOTE_MESSAGING" />',
  },
  {
    tag: "uses-permission",
    name: "android.permission.POST_NOTIFICATIONS",
    xml: '<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />',
  },
  {
    tag: "uses-permission",
    name: "android.permission.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS",
    xml: '<uses-permission android:name="android.permission.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS" />',
  },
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

const XML_NON_CODE_RE = /<!--[\s\S]*?-->|<!\[CDATA\[[\s\S]*?\]\]>|<\?[\s\S]*?\?>/g;

// 等长替换注释、CDATA 与处理指令为空格（保留换行），使掩码文本与原 XML 字符偏移完全一致。
function maskXmlNonCode(xml) {
  return xml.replace(XML_NON_CODE_RE, (seg) => seg.replace(/[^\r\n]/g, " "));
}

function parseTagAttrs(tagText) {
  const open = /^<[A-Za-z_][\w:.-]*/.exec(tagText);
  if (!open) return {};
  const attrs = {};
  const attrRe = /\s+([A-Za-z_][\w:.-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')/y;
  let cursor = open[0].length;
  while (cursor < tagText.length) {
    attrRe.lastIndex = cursor;
    const match = attrRe.exec(tagText);
    if (!match) break;
    attrs[match[1]] = match[2] ?? match[3] ?? "";
    cursor = attrRe.lastIndex;
  }
  return attrs;
}

function findOpeningTag(codeXml, tagName, predicate = () => true) {
  const tagRe = new RegExp(`<${tagName}(?=[\\s/>])(?:[^>"']|"[^"]*"|'[^']*')*>`, "gs");
  for (const match of codeXml.matchAll(tagRe)) {
    if (predicate(parseTagAttrs(match[0]))) {
      return { start: match.index, end: match.index + match[0].length, text: match[0] };
    }
  }
  return null;
}

function findClosingTag(codeXml, tagName) {
  const match = new RegExp(`</${tagName}\\s*>`, "g").exec(codeXml);
  return match ? { start: match.index, end: match.index + match[0].length, text: match[0] } : null;
}

function hasNamedTag(codeXml, tagName, nameValue) {
  return findOpeningTag(codeXml, tagName, (attrs) => attrs["android:name"] === nameValue) !== null;
}

function upsertTagAttr(tag, tagName, attr, value, indent) {
  const open = new RegExp(`^<${tagName}(?=[\\s/>])`).exec(tag);
  if (!open) return tag;
  // 按属性词法顺序逐个扫描，兼容单引号与 `=` 两侧空格，且避免误改其他属性值内的文本。
  const attrRe = /(\s+)([A-Za-z_][\w:.-]*)\s*=\s*(?:"[^"]*"|'[^']*')/y;
  let cursor = open[0].length;
  while (cursor < tag.length) {
    attrRe.lastIndex = cursor;
    const match = attrRe.exec(tag);
    if (!match) break;
    if (match[2] === attr) {
      return `${tag.slice(0, match.index)}${match[1]}${attr}="${value}"${tag.slice(match.index + match[0].length)}`;
    }
    cursor = attrRe.lastIndex;
  }
  return `${tag.slice(0, open[0].length)}\n${indent}${attr}="${value}"${tag.slice(open[0].length)}`;
}

export function patchManifestXml(rawXml) {
  let xml = rawXml;
  let codeXml = maskXmlNonCode(xml);
  let appOpen = findOpeningTag(codeXml, "application");
  if (!appOpen || !findClosingTag(codeXml, "application")) {
    throw new Error(
      "patch-android-manifest: AndroidManifest.xml 缺少 <application> 标签",
    );
  }
  const additions = REQUIRED_PERMISSIONS.filter(
    (item) => !hasNamedTag(codeXml, item.tag, item.name),
  );
  if (additions.length > 0) {
    const inserted = additions.map((item) => `    ${item.xml}`).join("\n");
    xml = `${xml.slice(0, appOpen.start)}${inserted}\n    ${xml.slice(appOpen.start)}`;
    codeXml = maskXmlNonCode(xml);
    appOpen = findOpeningTag(codeXml, "application");
  }
  let nextApp = upsertTagAttr(appOpen.text, "application", "android:allowBackup", "false", "        ");
  nextApp = upsertTagAttr(nextApp, "application", "android:fullBackupContent", "false", "        ");
  xml = `${xml.slice(0, appOpen.start)}${nextApp}${xml.slice(appOpen.end)}`;

  codeXml = maskXmlNonCode(xml);
  const mainActivity = findOpeningTag(
    codeXml,
    "activity",
    (attrs) => attrs["android:name"] === ".MainActivity",
  );
  if (!mainActivity) {
    throw new Error(
      'patch-android-manifest: AndroidManifest.xml 缺少 android:name=".MainActivity" 的 <activity> 标签',
    );
  }
  let nextActivity = upsertTagAttr(
    mainActivity.text,
    "activity",
    "android:windowSoftInputMode",
    "adjustResize",
    "            ",
  );
  nextActivity = upsertTagAttr(
    nextActivity,
    "activity",
    "android:launchMode",
    "singleTop",
    "            ",
  );
  xml = `${xml.slice(0, mainActivity.start)}${nextActivity}${xml.slice(mainActivity.end)}`;

  codeXml = maskXmlNonCode(xml);
  const appComponents = [];
  if (!hasNamedTag(codeXml, "provider", ".ApkUpdateFileProvider")) {
    appComponents.push(FILE_PROVIDER_XML);
  }
  if (!hasNamedTag(codeXml, "service", ".KeepAliveService")) {
    appComponents.push(KEEP_ALIVE_SERVICE_XML);
  }
  if (appComponents.length > 0) {
    const appClose = findClosingTag(codeXml, "application");
    xml = `${xml.slice(0, appClose.start)}${appComponents.join("\n")}\n    ${appClose.text}${xml.slice(appClose.end)}`;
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

export function isCliEntrypoint(argv1, moduleUrl = import.meta.url) {
  if (!argv1) return false;
  try {
    return realpathSync(argv1) === realpathSync(fileURLToPath(moduleUrl));
  } catch {
    return false;
  }
}

if (isCliEntrypoint(process.argv[1])) {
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
