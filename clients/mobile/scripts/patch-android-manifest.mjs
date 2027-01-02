// 在 `tauri android init` 生成原生工程后，注入权限、安全区、返回键、扫码与自动更新桥接。

import {
  copyFileSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

// 拒绝读写或覆盖软链目标（含悬空软链），防止写入逃逸到原生工程目录外。
function assertSafeEntry(targetPath, kind) {
  let stat;
  try {
    stat = lstatSync(targetPath);
  } catch (err) {
    if (err?.code === "ENOENT") return;
    throw err;
  }
  if (stat.isSymbolicLink()) {
    throw new Error(`patch-android-manifest: 拒绝跟随软链路径 ${targetPath}`);
  }
  if (kind === "file" ? !stat.isFile() : !stat.isDirectory()) {
    const label = kind === "file" ? "普通文件" : "目录";
    throw new Error(`patch-android-manifest: 目标路径不是${label} ${targetPath}`);
  }
}
const assertNotSymlink = (p) => assertSafeEntry(p, "file");
const assertDirNotSymlink = (p) => assertSafeEntry(p, "dir");

// 内容未变时不重写文件，保留原有 mtime 以便 Gradle 与 Cargo 复用增量缓存。
function writeTextIfChanged(filePath, content) {
  assertNotSymlink(filePath);
  if (existsSync(filePath) && readFileSync(filePath, "utf8") === content) return;
  writeFileSync(filePath, content);
}

function copyFileIfChanged(srcPath, destPath) {
  assertNotSymlink(destPath);
  if (existsSync(destPath) && readFileSync(destPath).equals(readFileSync(srcPath))) return;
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
  ["uses-permission", "android.permission.INTERNET"],
  ["uses-permission", "android.permission.ACCESS_NETWORK_STATE"],
  ["uses-permission", "android.permission.CAMERA"],
  ["uses-feature", "android.hardware.camera", ' android:required="false"'],
  ["uses-permission", "android.permission.REQUEST_INSTALL_PACKAGES"],
  ["uses-permission", "android.permission.FOREGROUND_SERVICE"],
  ["uses-permission", "android.permission.FOREGROUND_SERVICE_REMOTE_MESSAGING"],
  ["uses-permission", "android.permission.POST_NOTIFICATIONS"],
  ["uses-permission", "android.permission.VIBRATE"],
  ["uses-permission", "android.permission.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS"],
].map(([tag, name, extra = ""]) => ({ tag, name, xml: `<${tag} android:name="${name}"${extra} />` }));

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

const DATA_EXTRACTION_RULES_XML = `<?xml version="1.0" encoding="utf-8"?>
<data-extraction-rules>
    <cloud-backup>
        <exclude domain="root" path="." />
        <exclude domain="file" path="." />
        <exclude domain="database" path="." />
        <exclude domain="sharedpref" path="." />
        <exclude domain="external" path="." />
    </cloud-backup>
    <device-transfer>
        <exclude domain="root" path="." />
        <exclude domain="file" path="." />
        <exclude domain="database" path="." />
        <exclude domain="sharedpref" path="." />
        <exclude domain="external" path="." />
    </device-transfer>
</data-extraction-rules>
`;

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

// 词法级扫描 XML 标签边界，跳过引号内属性值，防止属性值中的伪标签或 `</application>` 误导匹配。
function scanXmlTags(codeXml) {
  const tags = [];
  for (let i = 0, n = codeXml.length; i < n; ) {
    const start = codeXml.indexOf("<", i);
    if (start === -1) break;
    if (codeXml[start + 1] === "/") {
      const m = /^<\/([A-Za-z_][\w:.-]*)\s*>/.exec(codeXml.slice(start));
      if (m) {
        const end = start + m[0].length;
        tags.push({ kind: "close", name: m[1], start, end, text: m[0], attrs: {} });
        i = end;
      } else i = start + 1;
      continue;
    }
    const open = /^<([A-Za-z_][\w:.-]*)(?=[\s/>])/.exec(codeXml.slice(start));
    if (!open) {
      i = start + 1;
      continue;
    }
    let j = start + open[0].length;
    while (j < n) {
      const ch = codeXml[j];
      if (ch === '"' || ch === "'") {
        const q = codeXml.indexOf(ch, j + 1);
        j = q === -1 ? n : q + 1;
        continue;
      }
      if (ch === ">") {
        const end = j + 1;
        const text = codeXml.slice(start, end);
        let k = j - 1;
        while (k > start && /\s/.test(codeXml[k])) k -= 1;
        tags.push({ kind: codeXml[k] === "/" ? "self" : "open", name: open[1], start, end, text, attrs: parseTagAttrs(text) });
        i = end;
        break;
      }
      j += 1;
    }
    if (j >= n) break;
  }
  return tags;
}

const isRemovedNode = (attrs) => attrs["tools:node"] === "remove" || attrs["tools:node"] === "removeAll";

function findOpeningTag(codeXml, tagName, predicate = () => true) {
  return scanXmlTags(codeXml).find((t) => t.kind !== "close" && t.name === tagName && predicate(t.attrs)) ?? null;
}

function findClosingTag(codeXml, tagName) {
  return scanXmlTags(codeXml).find((t) => t.kind === "close" && t.name === tagName) ?? null;
}

function hasNamedTag(codeXml, tagName, nameValue) {
  return findOpeningTag(codeXml, tagName, (a) => a["android:name"] === nameValue && !isRemovedNode(a)) !== null;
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
  const missingPermissions = [];
  for (const item of REQUIRED_PERMISSIONS) {
    if (hasNamedTag(codeXml, item.tag, item.name)) continue;
    const removed = findOpeningTag(
      codeXml,
      item.tag,
      (attrs) => attrs["android:name"] === item.name && isRemovedNode(attrs),
    );
    if (removed && removed.kind === "self") {
      xml = `${xml.slice(0, removed.start)}${item.xml}${xml.slice(removed.end)}`;
      codeXml = maskXmlNonCode(xml);
    } else {
      missingPermissions.push(item);
    }
  }
  if (missingPermissions.length > 0) {
    appOpen = findOpeningTag(codeXml, "application");
    const inserted = missingPermissions.map((item) => `    ${item.xml}`).join("\n");
    xml = `${xml.slice(0, appOpen.start)}${inserted}\n    ${xml.slice(appOpen.start)}`;
    codeXml = maskXmlNonCode(xml);
  }
  appOpen = findOpeningTag(codeXml, "application");
  let nextApp = upsertTagAttr(appOpen.text, "application", "android:allowBackup", "false", "        ");
  nextApp = upsertTagAttr(nextApp, "application", "android:fullBackupContent", "false", "        ");
  nextApp = upsertTagAttr(
    nextApp,
    "application",
    "android:dataExtractionRules",
    "@xml/data_extraction_rules",
    "        ",
  );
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
    "singleTask",
    "            ",
  );
  xml = `${xml.slice(0, mainActivity.start)}${nextActivity}${xml.slice(mainActivity.end)}`;

  codeXml = maskXmlNonCode(xml);
  const appComponents = [];
  for (const [tagName, compName, snippet] of [
    ["provider", ".ApkUpdateFileProvider", FILE_PROVIDER_XML],
    ["service", ".KeepAliveService", KEEP_ALIVE_SERVICE_XML],
  ]) {
    if (hasNamedTag(codeXml, tagName, compName)) continue;
    const removed = findOpeningTag(
      codeXml,
      tagName,
      (attrs) => attrs["android:name"] === compName && isRemovedNode(attrs),
    );
    if (removed && removed.kind === "self") {
      xml = `${xml.slice(0, removed.start)}${snippet.trim()}${xml.slice(removed.end)}`;
      codeXml = maskXmlNonCode(xml);
    } else {
      appComponents.push(snippet);
    }
  }
  if (appComponents.length > 0) {
    const appClose = findClosingTag(codeXml, "application");
    xml = `${xml.slice(0, appClose.start)}${appComponents.join("\n")}\n    ${appClose.text}${xml.slice(appClose.end)}`;
  }
  return xml;
}

// 等长遮罩 Kotlin 行注释与嵌套块注释，并跳过字符串字面量，保留原始字符偏移。
function maskKotlinComments(source) {
  const out = source.split("");
  const blank = (a, b) => {
    for (let k = a; k < b; k += 1) if (out[k] !== "\n" && out[k] !== "\r") out[k] = " ";
  };
  for (let i = 0, n = source.length; i < n; ) {
    const ch = source[i];
    const nxt = source[i + 1];
    if (ch === "/" && nxt === "/") {
      const start = i;
      i += 2;
      while (i < n && source[i] !== "\n") i += 1;
      blank(start, i);
    } else if (ch === "/" && nxt === "*") {
      const start = i;
      i += 2;
      let depth = 1;
      while (i < n && depth > 0) {
        if (source[i] === "/" && source[i + 1] === "*") {
          depth += 1;
          i += 2;
        } else if (source[i] === "*" && source[i + 1] === "/") {
          depth -= 1;
          i += 2;
        } else {
          i += 1;
        }
      }
      blank(start, i);
    } else if (source.startsWith('"""', i)) {
      const end = source.indexOf('"""', i + 3);
      i = end === -1 ? n : end + 3;
    } else if (ch === '"') {
      i += 1;
      while (i < n && source[i] !== '"') i += source[i] === "\\" ? 2 : 1;
      if (i < n) i += 1;
    } else if (ch === "'") {
      i += 1;
      while (i < n && source[i] !== "'") i += source[i] === "\\" ? 2 : 1;
      if (i < n) i += 1;
    } else {
      i += 1;
    }
  }
  return out.join("");
}

function findMatchingBrace(masked, openIdx) {
  let depth = 1;
  for (let i = openIdx + 1, n = masked.length; i < n; i += 1) {
    const ch = masked[i];
    if (masked.startsWith('"""', i)) {
      const end = masked.indexOf('"""', i + 3);
      i = end === -1 ? n : end + 2;
      continue;
    }
    if (ch === '"') {
      i += 1;
      while (i < n && masked[i] !== '"') i += masked[i] === "\\" ? 2 : 1;
      continue;
    }
    if (ch === "{") depth += 1;
    else if (ch === "}") {
      depth -= 1;
      if (depth === 0) return i;
    }
  }
  return -1;
}

function findBlockRange(masked, headerRe, start = 0, end = masked.length) {
  const slice = masked.slice(start, end);
  headerRe.lastIndex = 0;
  let match;
  while ((match = headerRe.exec(slice)) !== null) {
    const braceOpen = start + match.index + match[0].length - 1;
    const braceClose = findMatchingBrace(masked, braceOpen);
    if (braceClose !== -1 && braceClose < end) {
      return { start: braceOpen + 1, end: braceClose };
    }
  }
  return null;
}

export function patchBuildGradleKts(rawSource) {
  // 业务逻辑全部在 Rust 与 WebView 中，默认关闭 R8 全量字节码裁剪（节省约 40-50s），需要时可通过 MESH_ANDROID_MINIFY=1 开启。
  // 已初始化的 Gradle 工程会保留首次生成时的最低版本。
  const config = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"));
  const minSdk = config.bundle.android.minSdkVersion;
  let source = rawSource.replace(/^(\s*)minSdk\s*=\s*\d+\b/m, (_, indent) => `${indent}minSdk = ${minSdk}`);
  const masked = maskKotlinComments(source);
  const buildTypes = findBlockRange(masked, /\bbuildTypes\s*\{/g);
  const releaseBlock = buildTypes
    ? findBlockRange(
        masked,
        /(?:\b(?:getByName|named|create)\s*\(\s*"release"\s*\)|\brelease)\s*\{/g,
        buildTypes.start,
        buildTypes.end,
      )
    : null;
  if (!releaseBlock) {
    throw new Error(
      "patch-android-manifest: build.gradle.kts 缺少预期的 buildTypes release 配置块",
    );
  }
  const relMasked = masked.slice(releaseBlock.start, releaseBlock.end);
  const optimizationRe = /\boptimization\s*\{\s*enable\s*=\s*true\s*\}/;
  const isMinifyRe = /\bisMinifyEnabled\s*=\s*true\b/;
  const optMatch = optimizationRe.exec(relMasked);
  const minifyMatch = isMinifyRe.exec(relMasked);
  if (optMatch) {
    const absStart = releaseBlock.start + optMatch.index;
    const absEnd = absStart + optMatch[0].length;
    source = `${source.slice(0, absStart)}optimization {\n               enable = ${RELEASE_MINIFY_EXPR}\n            }${source.slice(absEnd)}`;
  } else if (minifyMatch) {
    const absStart = releaseBlock.start + minifyMatch.index;
    const absEnd = absStart + minifyMatch[0].length;
    source = `${source.slice(0, absStart)}isMinifyEnabled = ${RELEASE_MINIFY_EXPR}${source.slice(absEnd)}`;
  } else if (!relMasked.includes(RELEASE_MINIFY_EXPR)) {
    throw new Error(
      "patch-android-manifest: build.gradle.kts 的 release 块缺少预期的 optimization { enable = true } 配置块（或 isMinifyEnabled = true）",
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
  const appDir = path.join(androidGenRoot, "app");
  const mainDir = path.join(appDir, "src", "main");
  assertDirNotSymlink(appDir);
  assertDirNotSymlink(path.join(appDir, "src"));
  assertDirNotSymlink(mainDir);
  const manifestPath = path.join(mainDir, "AndroidManifest.xml");
  assertNotSymlink(manifestPath);
  if (!existsSync(manifestPath)) {
    throw new Error(`patch-android-manifest: 找不到 ${manifestPath}`);
  }
  writeTextIfChanged(
    manifestPath,
    patchManifestXml(readFileSync(manifestPath, "utf8")),
  );

  const resDir = path.join(mainDir, "res");
  const xmlDir = path.join(resDir, "xml");
  assertDirNotSymlink(resDir);
  assertDirNotSymlink(xmlDir);
  mkdirSync(xmlDir, { recursive: true });
  copyFileIfChanged(
    path.join(srcDir, "apk_update_paths.xml"),
    path.join(xmlDir, "apk_update_paths.xml"),
  );
  writeTextIfChanged(
    path.join(xmlDir, "data_extraction_rules.xml"),
    DATA_EXTRACTION_RULES_XML,
  );

  const drawableDir = path.join(resDir, "drawable");
  assertDirNotSymlink(drawableDir);
  mkdirSync(drawableDir, { recursive: true });
  copyFileIfChanged(
    path.join(srcDir, "ic_stat_meshagent.xml"),
    path.join(drawableDir, "ic_stat_meshagent.xml"),
  );

  const pkgDir = path.join(mainDir, "java", "dev", "meshagent", "mobile");
  let cur = mainDir;
  for (const part of ["java", "dev", "meshagent", "mobile"]) {
    cur = path.join(cur, part);
    assertDirNotSymlink(cur);
  }
  mkdirSync(pkgDir, { recursive: true });
  const kotlinFiles = readdirSync(srcDir, { withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith(".kt"))
    .map((entry) => entry.name)
    .sort();
  if (!kotlinFiles.includes("MainActivity.kt")) {
    throw new Error(`patch-android-manifest: ${srcDir} 缺少入口文件 MainActivity.kt`);
  }
  const expectedKotlin = new Set(kotlinFiles);
  for (const entry of readdirSync(pkgDir, { withFileTypes: true })) {
    if ((entry.isFile() || entry.isSymbolicLink()) && entry.name.endsWith(".kt") && !expectedKotlin.has(entry.name)) {
      unlinkSync(path.join(pkgDir, entry.name));
    }
  }
  for (const name of kotlinFiles) {
    copyFileIfChanged(path.join(srcDir, name), path.join(pkgDir, name));
  }
  const mainActivityPath = path.join(pkgDir, "MainActivity.kt");

  const buildGradlePath = path.join(appDir, "build.gradle.kts");
  assertNotSymlink(buildGradlePath);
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
