#!/usr/bin/env node
// 发版自动验货脚本：校验 GitHub Release 全部产物齐全、下载链接可达，并用内置公钥验签更新清单。
// 用法：node scripts/verify-release.mjs <vX.Y.Z> [owner/repo]

import crypto from "node:crypto";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import process from "node:process";

const [tag, repoArg] = process.argv.slice(2);
if (!tag || !/^v\d+\.\d+\.\d+([-.][A-Za-z0-9.]+)?$/.test(tag)) {
  console.error("用法: node scripts/verify-release.mjs <vX.Y.Z> [owner/repo]");
  process.exit(1);
}
const version = tag.slice(1);
const repo =
  repoArg ||
  process.env.GITHUB_REPOSITORY ||
  execFileSync("gh", ["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"], {
    encoding: "utf8",
  }).trim();

const tauriConf = JSON.parse(
  fs.readFileSync(path.resolve("clients/desktop/src-tauri/tauri.conf.json"), "utf8"),
);
const pubkeyB64 = tauriConf.plugins?.updater?.pubkey;
if (!pubkeyB64) throw new Error("tauri.conf.json 缺少 plugins.updater.pubkey");

// 解析 minisign 公钥与签名，使用 Node 内置 BLAKE2b-512 + Ed25519 做真实加密验签（零外部依赖）。
function parseMinisignPubkey(b64Wrapped) {
  const text = Buffer.from(b64Wrapped.trim(), "base64").toString("utf8");
  const keyLine = text
    .split(/\r?\n/)
    .map((l) => l.trim())
    .find((l) => l && !l.startsWith("untrusted comment:"));
  if (!keyLine) throw new Error("minisign 公钥缺少有效密钥行");
  const raw = Buffer.from(keyLine, "base64");
  if (raw.length !== 42 || raw.subarray(0, 2).toString("ascii") !== "Ed") {
    throw new Error("minisign 公钥格式非法");
  }
  const keyId = raw.subarray(2, 10);
  const edPub = raw.subarray(10, 42);
  // Ed25519 SubjectPublicKeyInfo (DER) 固定前缀 + 32 字节公钥
  const spki = Buffer.concat([Buffer.from("302a300506032b6570032100", "hex"), edPub]);
  return { keyId, key: crypto.createPublicKey({ key: spki, format: "der", type: "spki" }) };
}

function verifyMinisign(pubkeyB64Str, payloadBuf, sigTextRaw) {
  const { keyId, key } = parseMinisignPubkey(pubkeyB64Str);
  let text = sigTextRaw.trim();
  if (!text.includes("\n")) {
    text = Buffer.from(text, "base64").toString("utf8");
  }
  const lines = text.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
  const sigLine = lines.find((l) => !l.startsWith("untrusted comment:") && !l.startsWith("trusted comment:"));
  if (!sigLine) throw new Error("minisign 签名缺少有效签名行");
  const raw = Buffer.from(sigLine, "base64");
  if (raw.length !== 74) throw new Error(`minisign 签名长度异常: ${raw.length}`);
  const alg = raw.subarray(0, 2).toString("ascii");
  if (alg !== "ED") throw new Error(`不支持的 minisign 签名算法: ${alg}（要求预哈希 ED）`);
  if (!raw.subarray(2, 10).equals(keyId)) throw new Error("minisign 签名 keyId 与内置公钥不匹配");
  const sig = raw.subarray(10, 74);
  const prehash = crypto.createHash("blake2b512").update(payloadBuf).digest();
  if (!crypto.verify(null, prehash, key, sig)) {
    throw new Error("minisign Ed25519 验签失败");
  }
}

async function headCheck(url, expectedSize) {
  const res = await fetch(url, { method: "HEAD", redirect: "follow" });
  if (!res.ok) throw new Error(`下载地址不可达 (${res.status}): ${url}`);
  const len = Number(res.headers.get("content-length") || "0");
  if (len <= 0) throw new Error(`下载地址内容为空: ${url}`);
  if (expectedSize && len !== expectedSize) {
    throw new Error(`文件大小不匹配: 预期 ${expectedSize}，远端返回 ${len} (${url})`);
  }
  return len;
}

const assetsJson = execFileSync(
  "gh",
  ["release", "view", tag, "--repo", repo, "--json", "assets"],
  { encoding: "utf8" },
);
const assets = JSON.parse(assetsJson).assets ?? [];
const byName = new Map(assets.map((a) => [a.name, a]));

const relayTar = `mesh-wss-relay-${tag}-linux-x86_64.tar.gz`;
const relaySha = `${relayTar}.sha256`;
const apkName = `MeshAgent-${tag}-android-arm64.apk`;
const required = [
  "MeshAgent.app.tar.gz",
  "MeshAgent.app.tar.gz.sig",
  "latest.json",
  apkName,
  "android-latest.json",
  "android-latest.json.sig",
  relayTar,
  relaySha,
];
for (const name of required) {
  if (!byName.has(name)) throw new Error(`Release ${tag} 缺少必备产物: ${name}`);
}
if (![...byName.keys()].some((n) => n.endsWith(".dmg"))) {
  throw new Error(`Release ${tag} 缺少 macOS .dmg 安装包`);
}

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-verify-rel-"));
try {
  execFileSync(
    "gh",
    [
      "release",
      "download",
      tag,
      "--repo",
      repo,
      "-D",
      tmp,
      "-p",
      "latest.json",
      "-p",
      "MeshAgent.app.tar.gz.sig",
      "-p",
      "android-latest.json",
      "-p",
      "android-latest.json.sig",
      "-p",
      relaySha,
    ],
    { stdio: "pipe" },
  );

  // 1. 校验 macOS 更新清单与签名一致 + 链接可达
  const macManifest = JSON.parse(fs.readFileSync(path.join(tmp, "latest.json"), "utf8"));
  if (macManifest.version !== version) {
    throw new Error(`latest.json 版本 ${macManifest.version} != ${version}`);
  }
  const macSig = fs.readFileSync(path.join(tmp, "MeshAgent.app.tar.gz.sig"), "utf8").trim();
  const darwinEntry = macManifest.platforms?.["darwin-aarch64"];
  if (!darwinEntry?.url || darwinEntry.signature !== macSig) {
    throw new Error("latest.json 的 darwin-aarch64 签名与 MeshAgent.app.tar.gz.sig 不一致");
  }
  await headCheck(darwinEntry.url, byName.get("MeshAgent.app.tar.gz").size);

  // 2. 校验 Android 更新清单真实 minisign 验签 + 链接与体积一致
  const androidRaw = fs.readFileSync(path.join(tmp, "android-latest.json"));
  const androidSig = fs.readFileSync(path.join(tmp, "android-latest.json.sig"), "utf8");
  verifyMinisign(pubkeyB64, androidRaw, androidSig);
  const androidManifest = JSON.parse(androidRaw.toString("utf8"));
  if (androidManifest.version !== version || androidManifest.tag !== tag) {
    throw new Error(`android-latest.json 版本/标签不匹配: ${androidManifest.version}/${androidManifest.tag}`);
  }
  if (!/^[a-f0-9]{64}$/.test(androidManifest.sha256 || "")) {
    throw new Error("android-latest.json sha256 格式非法");
  }
  await headCheck(androidManifest.url, androidManifest.size);
  if (androidManifest.size !== byName.get(apkName).size) {
    throw new Error("android-latest.json size 与 Release APK 体积不一致");
  }

  // 3. 校验中继 sha256 文件格式
  const shaLine = fs.readFileSync(path.join(tmp, relaySha), "utf8").trim();
  if (!new RegExp(`^[a-f0-9]{64}\\s+\\*?${relayTar.replaceAll(".", "\\.")}$`).test(shaLine)) {
    throw new Error(`中继校验文件格式非法: ${shaLine}`);
  }

  console.log(`✅ Release ${tag} 验货通过：全部 ${assets.length} 份产物齐全，下载链接可达，内置公钥验签通过。`);
} finally {
  fs.rmSync(tmp, { recursive: true, force: true });
}
