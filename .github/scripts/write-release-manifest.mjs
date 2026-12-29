#!/usr/bin/env node
// 发版更新清单生成脚本（单一真源）：统一生成 macOS latest.json 与 Android android-latest.json。

import fs from "node:fs";
import path from "node:path";
import process from "node:process";

const [kind, ...args] = process.argv.slice(2);

if (kind === "macos") {
  const [version, platform, url, sigPath, outPath] = args;
  if (!version || !platform || !url || !sigPath || !outPath) {
    throw new Error("用法: write-release-manifest.mjs macos <version> <platform> <url> <sigPath> <outPath>");
  }
  const signature = fs.readFileSync(sigPath, "utf8").trim();
  if (!signature) throw new Error(`签名文件为空: ${sigPath}`);
  const wire = fs.readFileSync(path.resolve("crates/protocol/src/wire.rs"), "utf8");
  const protoMatch = wire.match(/pub const PROTOCOL_VERSION:\s*u16\s*=\s*(\d+);/);
  if (!protoMatch) throw new Error("无法从 crates/protocol/src/wire.rs 读取 PROTOCOL_VERSION");
  fs.writeFileSync(
    outPath,
    JSON.stringify(
      {
        version,
        protocol_version: Number(protoMatch[1]),
        pub_date: new Date().toISOString(),
        platforms: { [platform]: { url, signature } },
      },
      null,
      2,
    ) + "\n",
  );
} else if (kind === "android") {
  const [version, tag, url, sha256, size, outPath] = args;
  if (!version || !tag || !url || !sha256 || !size || !outPath) {
    throw new Error("用法: write-release-manifest.mjs android <version> <tag> <url> <sha256> <size> <outPath>");
  }
  fs.writeFileSync(
    outPath,
    JSON.stringify(
      {
        version,
        tag,
        url,
        sha256,
        size: Number(size),
        published_at: new Date().toISOString(),
      },
      null,
      2,
    ) + "\n",
  );
} else {
  throw new Error(`未知清单类型: ${kind ?? "(空)"}，仅支持 macos 或 android`);
}
