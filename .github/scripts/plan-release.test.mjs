// 按组件发版计划脚本单元测试：验证纯前端热更、服务端单端、跨协议与 Cargo.toml 非版本变更矩阵。

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  inspectVersion,
  classifyChangedFiles,
  computeReleasePlan,
  hasNonVersionCargoTomlChanges,
} from "./plan-release.mjs";

const SCRIPTS_DIR = path.dirname(fileURLToPath(import.meta.url));

test("hasNonVersionCargoTomlChanges 忽略发版版本号变更与首尾换行差异但拦截依赖与成员变更", () => {
  const base = `[workspace]\nmembers = ["crates/server"]\n[workspace.metadata.meshagent]\nversion = "0.10.39"\n[workspace.dependencies]\nserde = "1"\n`;
  const bumped = base.replace("0.10.39", "0.10.40");
  const depChanged = bumped.replace('serde = "1"', 'serde = "1.0.210"');
  assert.equal(hasNonVersionCargoTomlChanges(base, bumped), false);
  // 回归：git show 经 runCmd().trim() 剥离末尾换行而 fs.readFileSync 保留末尾换行，绝不能误判为非版本改动。
  assert.equal(hasNonVersionCargoTomlChanges(base.trim(), bumped), false);
  assert.equal(hasNonVersionCargoTomlChanges(base.replaceAll("\n", "\r\n"), bumped), false);
  assert.equal(hasNonVersionCargoTomlChanges(base, depChanged), true);
});

test("classifyChangedFiles 精准隔离前端、桌面、移动与中继依赖边界", () => {
  assert.deepEqual(classifyChangedFiles(["clients/ui/src/views/Chat.tsx"]), {
    ui: true,
    mac: false,
    android: false,
    relay: false,
  });
  assert.deepEqual(classifyChangedFiles(["crates/server/src/gateway/mod.rs"]), {
    ui: false,
    mac: true,
    android: false,
    relay: false,
  });
  assert.deepEqual(classifyChangedFiles(["crates/server/src/gateway/mod.rs", "clients/ui/src/App.tsx"]), {
    ui: true,
    mac: true,
    android: false,
    relay: false,
  });
  assert.deepEqual(classifyChangedFiles(["crates/connector/src/conn.rs"]), {
    ui: false,
    mac: true,
    android: true,
    relay: false,
  });
  assert.deepEqual(classifyChangedFiles(["crates/transport/wss-relay/src/main.rs"]), {
    ui: false,
    mac: true,
    android: false,
    relay: true,
  });
  assert.deepEqual(classifyChangedFiles(["Cargo.lock"]), {
    ui: false,
    mac: true,
    android: true,
    relay: true,
  });
});

test("computeReleasePlan 纯前端发版仅构建 UI 热更包并透传前序双端原生清单", () => {
  const plan = computeReleasePlan({
    version: "0.10.41",
    tag: "v0.10.41",
    prev: {
      macVersion: "0.10.40",
      macTag: "v0.10.40",
      androidVersion: "0.10.40",
      androidTag: "v0.10.40",
      relayVersion: "0.10.39",
      relayTag: "v0.10.39",
      uiVersion: "0.10.40",
      uiTag: "v0.10.40",
    },
    changed: { ui: true, mac: false, android: false, relay: false },
  });
  assert.equal(plan.need_ui, true);
  assert.equal(plan.need_mac, false);
  assert.equal(plan.mac_input, "");
  assert.equal(plan.need_android, false);
  assert.equal(plan.need_relay, false);
  assert.equal(plan.carry_mac_from, "v0.10.40");
  assert.equal(plan.carry_android_from, "v0.10.40");
  assert.equal(plan.carry_ui_from, "");
  assert.equal(plan.min_desktop_version, "0.10.40");
  assert.equal(plan.min_android_version, "0.10.40");
  assert.ok(plan.required_assets.includes("MeshAgent-ui-v0.10.41.tar.gz"));
  assert.ok(plan.required_assets.includes("latest.json"));
  assert.ok(plan.required_assets.includes("android-latest.json"));
  assert.ok(!plan.required_assets.includes("MeshAgent.app.tar.gz"));
  assert.ok(!plan.required_assets.some((a) => a.endsWith(".apk")));
});

test("computeReleasePlan 服务端+前端改版跳过 Android APK 但产出 UI 热更供移动端秒更", () => {
  const plan = computeReleasePlan({
    version: "0.10.42",
    tag: "v0.10.42",
    prev: {
      macVersion: "0.10.40",
      macTag: "v0.10.40",
      androidVersion: "0.10.40",
      androidTag: "v0.10.40",
      relayVersion: "0.10.39",
      relayTag: "v0.10.39",
      uiVersion: "0.10.41",
      uiTag: "v0.10.41",
    },
    changed: { ui: true, mac: true, android: false, relay: false },
  });
  assert.equal(plan.need_mac, true);
  assert.equal(plan.need_ui, true);
  assert.equal(plan.need_android, false);
  assert.equal(plan.need_relay, false);
  assert.equal(plan.min_desktop_version, "0.10.42");
  assert.equal(plan.min_android_version, "0.10.40");
  assert.equal(plan.carry_android_from, "v0.10.40");
});

test("computeReleasePlan 本机包走云端签名并构建其他必需组件", () => {
  const plan = computeReleasePlan({
    version: "0.10.42",
    tag: "v0.10.42",
    macInput: "mac-input",
    forceMac: true,
    existingAssets: ["MeshAgent_0.10.42_aarch64.dmg", "MeshAgent.app.tar.gz"],
    prev: {
      macVersion: "0.10.40",
      macTag: "v0.10.40",
      androidVersion: "0.10.40",
      androidTag: "v0.10.40",
      relayVersion: "0.10.39",
      relayTag: "v0.10.39",
      uiVersion: "0.10.41",
      uiTag: "v0.10.41",
    },
    changed: { ui: true, mac: true, android: false, relay: false },
  });
  assert.equal(plan.mac_input, "mac-input");
  assert.equal(plan.need_mac, true);
  assert.equal(plan.need_ui, true);
  assert.equal(plan.need_android, false);
  assert.ok(plan.required_assets.includes("MeshAgent-ui-v0.10.42.tar.gz"));
  assert.ok(plan.required_assets.includes("MeshAgent.app.tar.gz.sig"));
});

test("已发布版本只读，手动强制也不可重建", () => {
  const run = (cmd) => (cmd === "git" ? "" : JSON.stringify([{ tagName: "v1.0.0", isDraft: false }]));
  assert.throws(() => inspectVersion("v1.0.0", "a".repeat(40), run), /已公开/);
});

test("重跑不复用草稿同名资产", () => {
  const plan = computeReleasePlan({
    version: "1.0.0",
    tag: "v1.0.0",
    existingAssets: [
      "MeshAgent-ui-v1.0.0.tar.gz",
      "MeshAgent-ui-v1.0.0.tar.gz.sig",
      "ui-latest.json",
      "ui-latest.json.sig",
    ],
  });
  assert.equal(plan.need_ui, true);
});

test("仅最终任务可改动正式版本，必须等待 CI 和所有构建", () => {
  const workflow = fs.readFileSync(path.join(SCRIPTS_DIR, "../workflows/release.yml"), "utf8");
  const [build, publish] = workflow.split("\n  publish:");
  assert.doesNotMatch(
    build,
    /gh release (edit|upload)|publish-release|contents: write|restore-git-mtime|release-fast-cleanup/,
  );
  assert.match(
    publish,
    /needs: \[prepare, ci, release-ui, release-macos, release-wss-relay, release-android\]/,
  );
  assert.match(publish, /needs.ci.result == 'success'/);
  const ci = fs.readFileSync(path.join(SCRIPTS_DIR, "../workflows/ci.yml"), "utf8");
  assert.match(ci, /node --test \.github\/scripts\//);
  for (const src of [ci, workflow]) assert.doesNotMatch(src, /restore-git-mtime|^ +target$/m);
});

test("本机包不等云端 Mac，由最终任务直接读取临时草稿和签名", () => {
  const workflow = fs.readFileSync(path.join(SCRIPTS_DIR, "../workflows/release.yml"), "utf8");
  const [build, publish] = workflow.split("\n  publish:");
  assert.match(
    build,
    /release-macos:[\s\S]*?if: needs\.prepare\.outputs\.need_mac == 'true' && needs\.prepare\.outputs\.mac_input == ''/,
  );
  assert.doesNotMatch(build, /mac-input\.mjs --download/);
  assert.match(
    publish,
    /mac-input\.mjs --download[\s\S]*signer sign "\$ARTIFACT"[\s\S]*publish-release\.mjs/,
  );
});
