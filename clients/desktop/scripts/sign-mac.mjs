// macOS 代码签名身份解析与由内向外（inside-out）签名工具。
//
// 优先级：
// 1. 显式传入的 APPLE_SIGNING_IDENTITY（支持 "-" 强制 ad-hoc、证书名或 40 位 SHA-1 指纹）；
// 2. 自动检测本机钥匙串中有效的 "Developer ID Application: ..." 官方证书；
// 3. 自动检测本机钥匙串中有效的 "MeshAgent Local Signing" 固定本地代码签名证书；
// 4. 以上均无时回退 ad-hoc ("-")，并提示可通过 `make setup-mac-cert` 建立稳定身份。

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const DEFAULT_LOCAL_CERT_NAME = "MeshAgent Local Signing";
export const DEFAULT_ENTITLEMENTS_PATH = path.join(__dirname, "entitlements.mac.plist");

const IDENTITY_LINE_RE = /^\s*\d+\)\s+([0-9A-Fa-f]{40})\s+"([^"]+)"(?:\s+\(([^)]+)\))?\s*$/;
const SHA1_RE = /^[0-9A-Fa-f]{40}$/;

// Mach-O 32/64 位及 Universal Fat 魔数（含大小端）。
const MACHO_MAGICS = new Set([
  0xfeedface, 0xcefaedfe, 0xfeedfacf, 0xcffaedfe, 0xcafebabe, 0xbebafeca, 0xcafebabf, 0xbfbafeca,
]);

/**
 * 解析 `security find-identity -v -p codesigning` 输出中的有效签名身份。
 * 自动过滤带错误状态后缀（如 CSSMERR_TP_NOT_TRUSTED / REVOKED）的失效项。
 */
export function parseCodesignIdentities(stdout) {
  const results = [];
  for (const line of String(stdout ?? "").split(/\r?\n/)) {
    const match = line.match(IDENTITY_LINE_RE);
    if (!match) continue;
    const [, sha1, name, status] = match;
    if (status && status.trim()) continue;
    results.push({ sha1: sha1.toUpperCase(), name });
  }
  return results;
}

function isDeveloperIdName(name) {
  return name.startsWith("Developer ID Application:");
}

/**
 * 按优先级决定本次打包使用的 macOS 代码签名身份。
 * @param {string | undefined} envValue APPLE_SIGNING_IDENTITY 环境变量值
 * @param {Array<{ sha1: string, name: string }>} identities 钥匙串中有效代码签名身份
 * @param {string} [localCertName] 本机固定自建证书名称
 */
export function selectSigningIdentity(
  envValue,
  identities,
  localCertName = DEFAULT_LOCAL_CERT_NAME,
) {
  const explicit = typeof envValue === "string" ? envValue.trim() : "";
  if (explicit) {
    if (explicit === "-") {
      return { identity: "-", mode: "adhoc", label: "ad-hoc (-)", explicit: true };
    }
    if (SHA1_RE.test(explicit)) {
      const normalized = explicit.toUpperCase();
      const matched = identities.find((item) => item.sha1.toUpperCase() === normalized);
      if (matched) {
        const mode = isDeveloperIdName(matched.name) ? "developer_id" : "local_cert";
        return {
          identity: normalized,
          mode,
          label: `${matched.name} (${normalized.slice(0, 8)})`,
          explicit: true,
        };
      }
      return {
        identity: normalized,
        mode: "local_cert",
        label: normalized,
        explicit: true,
      };
    }
    const mode = isDeveloperIdName(explicit) ? "developer_id" : "local_cert";
    return { identity: explicit, mode, label: explicit, explicit: true };
  }

  const devId = identities.find((item) => isDeveloperIdName(item.name));
  if (devId) {
    return {
      identity: devId.sha1,
      mode: "developer_id",
      label: `${devId.name} (${devId.sha1.slice(0, 8)})`,
      explicit: false,
    };
  }

  const localCert = identities.find((item) => item.name === localCertName);
  if (localCert) {
    return {
      identity: localCert.sha1,
      mode: "local_cert",
      label: `${localCert.name} (${localCert.sha1.slice(0, 8)})`,
      explicit: false,
    };
  }

  return { identity: "-", mode: "adhoc", label: "ad-hoc (-)", explicit: false };
}

/** 查询当前 macOS 钥匙串中全部受信任的有效代码签名身份。 */
export function isEntrypointModule(metaUrl, argv1 = process.argv[1]) {
  if (!argv1) return false;
  try {
    if (!fs.existsSync(argv1)) return false;
    return fs.realpathSync(argv1) === fs.realpathSync(fileURLToPath(metaUrl));
  } catch {
    return false;
  }
}

export function listValidCodesignIdentities() {
  try {
    const stdout = execFileSync("/usr/bin/security", ["find-identity", "-v", "-p", "codesigning"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
    return parseCodesignIdentities(stdout);
  } catch {
    return [];
  }
}

export function resolveSigningIdentity(
  envValue = process.env.APPLE_SIGNING_IDENTITY,
  localCertName = process.env.MESHAGENT_LOCAL_CERT_NAME?.trim() || DEFAULT_LOCAL_CERT_NAME,
) {
  const explicit = typeof envValue === "string" ? envValue.trim() : "";
  if (explicit === "-") {
    return selectSigningIdentity(explicit, [], localCertName);
  }
  const identities = listValidCodesignIdentities();
  if (explicit) {
    const selected = selectSigningIdentity(explicit, identities, localCertName);
    if (
      SHA1_RE.test(explicit) &&
      !identities.some((item) => item.sha1.toUpperCase() === explicit.toUpperCase())
    ) {
      console.warn(
        `警告：未在有效代码签名身份中找到指纹 ${explicit.toUpperCase()}，无法确认其是否为 Developer ID Application`,
      );
    }
    return selected;
  }
  return selectSigningIdentity(undefined, identities, localCertName);
}

/** 通过前 4 字节魔数判断普通文件（跳过软链）是否为 Mach-O 可执行文件或动态库。 */
export function isMachOFile(filePath) {
  let stat;
  try {
    stat = fs.lstatSync(filePath);
  } catch {
    return false;
  }
  if (!stat.isFile() || stat.isSymbolicLink() || stat.size < 4) return false;
  let fd;
  try {
    fd = fs.openSync(filePath, "r");
    const buf = Buffer.allocUnsafe(4);
    const read = fs.readSync(fd, buf, 0, 4, 0);
    if (read < 4) return false;
    return MACHO_MAGICS.has(buf.readUInt32BE(0));
  } catch {
    return false;
  } finally {
    if (fd !== undefined) fs.closeSync(fd);
  }
}

function isNestedBundleDir(name) {
  return name.endsWith(".framework") || name.endsWith(".app") || name.endsWith(".xpc");
}

function isMainExecutableOfBundle(filePath, ownerBundlePath) {
  const rel = path.relative(ownerBundlePath, filePath).split(path.sep);
  if (ownerBundlePath.endsWith(".app") || ownerBundlePath.endsWith(".xpc")) {
    return rel.length === 3 && rel[0] === "Contents" && rel[1] === "MacOS";
  }
  if (ownerBundlePath.endsWith(".framework")) {
    // Versions/<ver>/<FrameworkName> 是框架主二进制，由签整个 .framework 包时统一封签。
    const base = path.basename(ownerBundlePath, ".framework");
    return rel.length === 3 && rel[0] === "Versions" && rel[2] === base;
  }
  return false;
}

/**
 * 收集 .app 包内需要由内向外签名的全部目标（严格跳过符号链接）：
 * 1. 深层嵌套的叶节点 Mach-O 文件（动态库、helper 二进制、sidecar、.node 模块等）；
 * 2. 嵌套的 .framework / .xpc / .app 包（按路径深度从深到浅）；
 * 3. 最外层 .app 包本身。
 */
export function collectSignTargets(appPath) {
  const leafMachOs = [];
  const nestedFrameworks = [];
  const nestedApps = [];

  function walk(dir, ownerBundle) {
    let entries;
    try {
      entries = fs.readdirSync(dir, { withFileTypes: true });
    } catch {
      return;
    }
    entries.sort((a, b) => a.name.localeCompare(b.name));
    for (const entry of entries) {
      if (entry.isSymbolicLink()) continue;
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        if (isNestedBundleDir(entry.name)) {
          walk(full, full);
          if (entry.name.endsWith(".framework")) {
            nestedFrameworks.push(full);
          } else {
            nestedApps.push(full);
          }
        } else {
          walk(full, ownerBundle);
        }
      } else if (entry.isFile()) {
        if (isMainExecutableOfBundle(full, ownerBundle)) continue;
        if (isMachOFile(full)) {
          leafMachOs.push(full);
        }
      }
    }
  }

  const contentsDir = path.join(appPath, "Contents");
  if (fs.existsSync(contentsDir)) {
    walk(contentsDir, appPath);
  }

  const byDepthDesc = (a, b) => {
    const depthDiff = b.split(path.sep).length - a.split(path.sep).length;
    return depthDiff !== 0 ? depthDiff : a.localeCompare(b);
  };
  leafMachOs.sort(byDepthDesc);
  nestedFrameworks.sort(byDepthDesc);
  nestedApps.sort(byDepthDesc);

  return [...leafMachOs, ...nestedFrameworks, ...nestedApps, appPath];
}

export function shouldAttachEntitlements(targetPath) {
  return (
    targetPath.endsWith(".app") ||
    targetPath.endsWith(".xpc") ||
    targetPath.endsWith(".framework")
  );
}

export function buildCodesignArgs(
  targetPath,
  selection,
  entitlementsPath = DEFAULT_ENTITLEMENTS_PATH,
) {
  if (selection.mode === "developer_id") {
    const args = ["--force", "--options", "runtime", "--timestamp"];
    if (entitlementsPath && shouldAttachEntitlements(targetPath)) {
      args.push("--entitlements", entitlementsPath);
    }
    args.push("--sign", selection.identity, targetPath);
    return args;
  }
  if (selection.mode === "local_cert") {
    return ["--force", "--timestamp=none", "--sign", selection.identity, targetPath];
  }
  return ["--force", "--sign", "-", targetPath];
}

/**
 * 按 Apple 规范由内向外签名整个 .app，并执行 `--verify --deep --strict` 校验。
 */
export function signMacApp(
  appPath,
  selection = resolveSigningIdentity(),
  entitlementsPath = DEFAULT_ENTITLEMENTS_PATH,
) {
  if (selection.mode === "developer_id" && !fs.existsSync(entitlementsPath)) {
    throw new Error(`Developer ID 签名缺少 entitlements 文件: ${entitlementsPath}`);
  }
  const targets = collectSignTargets(appPath);
  console.log(`macOS 代码签名：${selection.label}（共 ${targets.length} 项）`);
  if (selection.mode === "adhoc" && !selection.explicit) {
    console.log(
      "提示：未检测到固定代码签名证书，已回退 ad-hoc (-) 签名；运行 `make setup-mac-cert` 创建本机固定证书后，升级将保留稳定应用身份",
    );
  }
  for (const target of targets) {
    execFileSync("/usr/bin/codesign", buildCodesignArgs(target, selection, entitlementsPath), {
      stdio: "inherit",
    });
  }
  execFileSync("/usr/bin/codesign", ["--verify", "--deep", "--strict", appPath], {
    stdio: "inherit",
  });
  return selection;
}
