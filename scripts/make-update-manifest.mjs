#!/usr/bin/env node
// 生成 Tauri 自动更新清单 latest.json（本地发版与 GitHub 云端发版共用）。
// 用法：node scripts/make-update-manifest.mjs <下载目录HTTPS前缀> <输出文件> <平台=更新包路径>...

import fs from "node:fs";
import path from "node:path";
import process from "node:process";

const [baseUrl, outputFile, ...entries] = process.argv.slice(2);
if (!baseUrl || !outputFile || entries.length === 0) {
  console.error(
    "用法: node scripts/make-update-manifest.mjs <https://.../download/> <latest.json路径> <平台=更新包路径>...",
  );
  process.exit(1);
}

const tauriConf = JSON.parse(
  fs.readFileSync(path.resolve("clients/desktop/src-tauri/tauri.conf.json"), "utf8"),
);
const version = tauriConf.version;
const root = new URL(baseUrl);
if (root.protocol !== "https:" || !root.pathname.endsWith("/")) {
  throw new Error(`下载地址必须是以 / 结尾的 HTTPS 目录: ${baseUrl}`);
}

const platforms = {};
for (const entry of entries) {
  const eq = entry.indexOf("=");
  if (eq <= 0) {
    throw new Error(`参数格式错误，应为 平台=文件路径: ${entry}`);
  }
  const platform = entry.slice(0, eq);
  const artifact = entry.slice(eq + 1);
  if (!fs.existsSync(artifact)) {
    throw new Error(`找不到更新包文件: ${artifact}`);
  }
  const sigPath = `${artifact}.sig`;
  if (!fs.existsSync(sigPath)) {
    throw new Error(`找不到对应的签名文件: ${sigPath}`);
  }
  const signature = fs.readFileSync(sigPath, "utf8").trim();
  if (!signature) {
    throw new Error(`签名文件为空: ${sigPath}`);
  }
  platforms[platform] = {
    url: new URL(encodeURIComponent(path.basename(artifact)), root).href,
    signature,
  };
}

const manifest = {
  version,
  pub_date: new Date().toISOString(),
  platforms,
};

fs.mkdirSync(path.dirname(outputFile), { recursive: true });
fs.writeFileSync(outputFile, `${JSON.stringify(manifest, null, 2)}\n`, "utf8");
console.log(`已生成更新清单: ${outputFile} (v${version})`);
