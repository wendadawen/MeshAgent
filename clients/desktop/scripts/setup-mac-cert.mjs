// 一键在本机 macOS 登录钥匙串创建并信任固定代码签名证书（"MeshAgent Local Signing"）。
//
// 作用：替代每次构建都改变 cdhash 的 ad-hoc ("-") 临时签名，让本地打包/升级后的
// MeshAgent.app 与 MeshAgent Helper.app 保持固定证书身份锚点，避免升级后权限与白名单频繁失效。
// 注意：仅信任 codeSign 策略（不授予 SSL 或全局根信任），信任步骤会触发 macOS 原生身份确认弹窗。

import { execFileSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { DEFAULT_LOCAL_CERT_NAME, listValidCodesignIdentities } from "./sign-mac.mjs";

const CERT_DAYS = 3650;

/** 生成兼容 macOS LibreSSL 3.x 与 OpenSSL 3.x 的代码签名证书配置。 */
export function buildOpensslConfig(certName = DEFAULT_LOCAL_CERT_NAME) {
  const safeName = certName.replace(/[\r\n]/g, "").trim();
  if (!safeName) {
    throw new Error("证书名称不能为空");
  }
  return [
    "[req]",
    "distinguished_name = req_dn",
    "x509_extensions = v3_codesign",
    "prompt = no",
    "",
    "[req_dn]",
    `CN = ${safeName}`,
    "",
    "[v3_codesign]",
    "basicConstraints = critical, CA:FALSE",
    "keyUsage = critical, digitalSignature",
    "extendedKeyUsage = critical, codeSigning",
    "subjectKeyIdentifier = hash",
    "",
  ].join("\n");
}

function defaultUserKeychainPath() {
  const raw = execFileSync("/usr/bin/security", ["default-keychain", "-d", "user"], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  }).trim();
  const match = raw.match(/"([^"]+)"/);
  return match?.[1] || raw;
}

function findExistingUntrustedCertPem(certName, keychain) {
  try {
    const allOut = execFileSync("/usr/bin/security", ["find-identity", "-p", "codesigning", keychain], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });
    if (!allOut.includes(`"${certName}"`)) return null;
    const pem = execFileSync(
      "/usr/bin/security",
      ["find-certificate", "-c", certName, "-p", keychain],
      { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    ).trim();
    return pem.includes("BEGIN CERTIFICATE") ? pem : null;
  } catch {
    return null;
  }
}

function setupLocalMacCert() {
  if (process.platform !== "darwin") {
    throw new Error("setup-mac-cert 仅支持 macOS");
  }
  const certName = process.env.MESHAGENT_LOCAL_CERT_NAME?.trim() || DEFAULT_LOCAL_CERT_NAME;
  const existing = listValidCodesignIdentities().find((item) => item.name === certName);
  if (existing) {
    console.log(`已存在有效的本机代码签名证书：「${existing.name}」（SHA-1: ${existing.sha1}）`);
    console.log("后续执行 `make build` / `make release` / `make release-mac-upload` 会自动使用该证书签名。");
    return;
  }

  const keychain = defaultUserKeychainPath();
  if (!keychain || !fs.existsSync(keychain)) {
    throw new Error(`无法定位当前用户默认登录钥匙串：${keychain || "空路径"}`);
  }

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "meshagent-cert-"));
  fs.chmodSync(tmpDir, 0o700);
  try {
    const certPath = path.join(tmpDir, "codesign.pem");
    const existingPem = findExistingUntrustedCertPem(certName, keychain);
    if (existingPem) {
      // 复用上次已导入但尚未完成信任确认的同名证书，避免钥匙串内堆积重复证书。
      console.log(`检测到钥匙串中已存在尚未授予信任的证书「${certName}」，直接补全信任…`);
      fs.writeFileSync(certPath, `${existingPem}\n`, { mode: 0o600 });
    } else {
      const cfgPath = path.join(tmpDir, "codesign.cnf");
      const keyPath = path.join(tmpDir, "codesign.key");
      const p12Path = path.join(tmpDir, "codesign.p12");
      const p12Pass = crypto.randomBytes(24).toString("hex");

      fs.writeFileSync(cfgPath, buildOpensslConfig(certName), { mode: 0o600 });

      console.log(`正在生成本机 10 年期代码签名证书「${certName}」…`);
      execFileSync(
        "/usr/bin/openssl",
        [
          "req",
          "-x509",
          "-newkey",
          "rsa:2048",
          "-nodes",
          "-days",
          String(CERT_DAYS),
          "-sha256",
          "-config",
          cfgPath,
          "-extensions",
          "v3_codesign",
          "-keyout",
          keyPath,
          "-out",
          certPath,
        ],
        { stdio: ["ignore", "pipe", "pipe"] },
      );

      execFileSync(
        "/usr/bin/openssl",
        [
          "pkcs12",
          "-export",
          "-inkey",
          keyPath,
          "-in",
          certPath,
          "-out",
          p12Path,
          "-name",
          certName,
          "-passout",
          "env:MESH_P12_PASS",
        ],
        {
          env: { ...process.env, MESH_P12_PASS: p12Pass },
          stdio: ["ignore", "pipe", "pipe"],
        },
      );

      console.log(`正在导入证书至登录钥匙串：${keychain}`);
      execFileSync(
        "/usr/bin/security",
        [
          "import",
          p12Path,
          "-k",
          keychain,
          "-P",
          p12Pass,
          "-T",
          "/usr/bin/codesign",
          "-T",
          "/usr/bin/security",
        ],
        { stdio: "inherit" },
      );
    }

    console.log("正在为该证书授予「代码签名（codeSign）」信任，请在系统弹窗中确认…");
    execFileSync(
      "/usr/bin/security",
      ["add-trusted-cert", "-r", "trustRoot", "-p", "codeSign", "-k", keychain, certPath],
      { stdio: "inherit" },
    );

    const verified = listValidCodesignIdentities().find((item) => item.name === certName);
    if (!verified) {
      throw new Error(
        `证书已导入，但未在有效代码签名列表中生效；请在「钥匙串访问」中将「${certName}」的「代码签名」设为「始终信任」`,
      );
    }
    console.log("");
    console.log(`完成！本机固定代码签名证书已就绪：「${verified.name}」（SHA-1: ${verified.sha1}）`);
    console.log("以后每次 `make build` / `make release` 会自动使用该证书签名，不再回退临时 ad-hoc 签名。");
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

const isEntrypoint =
  process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isEntrypoint) {
  setupLocalMacCert();
}
