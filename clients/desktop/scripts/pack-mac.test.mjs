import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { findCachedElectronZip, resolveElectronDist } from "./pack-mac.mjs";

test("findCachedElectronZip 支持根目录与哈希子目录查找对应架构 Electron 压缩包", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-pack-mac-test-"));
  try {
    assert.equal(findCachedElectronZip(root, "45.8.2", "arm64"), null);

    const nestedDir = path.join(root, "c2aad34434ac");
    fs.mkdirSync(nestedDir, { recursive: true });
    const otherZip = path.join(nestedDir, "electron-v35.7.5-darwin-arm64.zip");
    const targetZip = path.join(nestedDir, "electron-v45.8.2-darwin-arm64.zip");
    fs.writeFileSync(otherZip, "other");
    fs.writeFileSync(targetZip, "target");

    assert.equal(findCachedElectronZip(root, "45.8.2", "arm64"), targetZip);
    assert.equal(findCachedElectronZip(root, "45.8.2", "x64"), null);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("resolveElectronDist 优先复用 node_modules/electron/dist 与 target/electron-dist-cache", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-pack-dist-test-"));
  try {
    const electronDir = path.join(root, "node_modules", "electron");
    const targetDir = path.join(root, "target");
    const emptyCache = path.join(root, "empty-cache");
    fs.mkdirSync(electronDir, { recursive: true });
    fs.mkdirSync(targetDir, { recursive: true });
    fs.mkdirSync(emptyCache, { recursive: true });

    // 均不存在时安全回退 null（交给 electron-builder 正常下载）
    assert.equal(resolveElectronDist(electronDir, "45.8.2", "arm64", targetDir, emptyCache), null);

    // 命中 target/electron-dist-cache/<ver>-<arch>/Electron.app 时直接复用
    const cachedDist = path.join(targetDir, "electron-dist-cache", "45.8.2-arm64");
    fs.mkdirSync(path.join(cachedDist, "Electron.app"), { recursive: true });
    assert.equal(
      resolveElectronDist(electronDir, "45.8.2", "arm64", targetDir, emptyCache),
      cachedDist,
    );

    // 若 node_modules/electron/dist/Electron.app 存在则最高优先级
    const pkgDist = path.join(electronDir, "dist");
    fs.mkdirSync(path.join(pkgDist, "Electron.app"), { recursive: true });
    assert.equal(
      resolveElectronDist(electronDir, "45.8.2", "arm64", targetDir, emptyCache),
      pkgDist,
    );
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
