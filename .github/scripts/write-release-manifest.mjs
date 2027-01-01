#!/usr/bin/env node
// 发版更新清单生成脚本（单一真源）：统一生成 macOS latest.json、Android android-latest.json 与共享前端 ui-latest.json。

import fs from "node:fs";
import path from "node:path";
import process from "node:process";

function readProtocolVersion() {
  const wire = fs.readFileSync(path.resolve("crates/protocol/src/wire.rs"), "utf8");
  const protoMatch = wire.match(/pub const PROTOCOL_VERSION:\s*u16\s*=\s*(\d+);/);
  if (!protoMatch) throw new Error("无法从 crates/protocol/src/wire.rs 读取 PROTOCOL_VERSION");
  return Number(protoMatch[1]);
}

const [kind, ...args] = process.argv.slice(2);

if (kind === "macos") {
  const [version, platform, url, archivePath, outPath] = args;
  if (!version || !platform || !url || !archivePath || !outPath) {
    throw new Error(
      "用法: write-release-manifest.mjs macos <version> <platform> <url> <archivePath> <outPath>",
    );
  }
  const sigPath = archivePath + ".sig";
  const size = fs.statSync(archivePath).size;
  if (!size) throw new Error("安装包为空");
  const signature = fs.readFileSync(sigPath, "utf8").trim();
  if (!signature) throw new Error(`签名文件为空: ${sigPath}`);
  fs.writeFileSync(
    outPath,
    JSON.stringify(
      {
        version,
        protocol_version: readProtocolVersion(),
        pub_date: new Date().toISOString(),
        platforms: { [platform]: { url, signature, size } },
      },
      null,
      2,
    ) + "\n",
  );
} else if (kind === "android") {
  const [version, tag, url, sha256, size, outPath] = args;
  if (!version || !tag || !url || !sha256 || !size || !outPath) {
    throw new Error(
      "用法: write-release-manifest.mjs android <version> <tag> <url> <sha256> <size> <outPath>",
    );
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
} else if (kind === "ui") {
  const [version, minDesktopVersion, minAndroidVersion, url, sha256, size, outPath] = args;
  if (!version || !minDesktopVersion || !minAndroidVersion || !url || !sha256 || !size || !outPath) {
    throw new Error(
      "用法: write-release-manifest.mjs ui <version> <minDesktopVersion> <minAndroidVersion> <url> <sha256> <size> <outPath>",
    );
  }
  fs.writeFileSync(
    outPath,
    JSON.stringify(
      {
        version,
        min_desktop_version: minDesktopVersion,
        min_android_version: minAndroidVersion,
        protocol_version: readProtocolVersion(),
        url,
        sha256,
        size: Number(size),
        pub_date: new Date().toISOString(),
      },
      null,
      2,
    ) + "\n",
  );
} else {
  throw new Error(`未知清单类型: ${kind ?? "(空)"}，仅支持 macos、android 或 ui`);
}
