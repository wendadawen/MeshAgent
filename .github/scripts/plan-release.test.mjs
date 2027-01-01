// 按组件发版计划脚本单元测试：验证纯前端热更、服务端单端、跨协议与 Cargo.toml 非版本变更矩阵。

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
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
  assert.deepEqual(
    classifyChangedFiles(["crates/server/src/gateway/mod.rs", "clients/ui/src/App.tsx"]),
    {
      ui: true,
      mac: true,
      android: false,
      relay: false,
    },
  );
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
  assert.equal(plan.need_mac_sign, false);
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

test("computeReleasePlan sign_only 模式与主 push 保持相同 required_assets 且仅补签本机 Mac 包", () => {
  const plan = computeReleasePlan({
    version: "0.10.42",
    tag: "v0.10.42",
    macMode: "sign_only",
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
  assert.equal(plan.need_mac_sign, true);
  assert.equal(plan.need_mac, false);
  assert.equal(plan.need_ui, false);
  assert.equal(plan.need_android, false);
  assert.ok(plan.required_assets.includes("MeshAgent-ui-v0.10.42.tar.gz"));
  assert.ok(plan.required_assets.includes("MeshAgent.app.tar.gz.sig"));
});

test("publish-release.sh --strict 在已由前置任务公开并删去 release-plan.json 时不误报跳过端缺失", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-publish-test-"));
  try {
    const stubGh = path.join(tmpDir, "gh");
    fs.writeFileSync(
      `${stubGh}.sh`,
      `if [ "$1" = "release" ] && [ "$2" = "view" ]; then
  cat "$STUB_RELEASE_JSON"
  exit 0
fi
exit 1
`,
    );
    fs.symlinkSync(path.join(SCRIPTS_DIR, "../../tests/fixtures/run-script.sh"), stubGh);
    const runStrict = (payload) => {
      const jsonPath = path.join(tmpDir, "release.json");
      fs.writeFileSync(jsonPath, JSON.stringify(payload));
      return spawnSync("bash", [path.join(SCRIPTS_DIR, "publish-release.sh"), "--strict"], {
        encoding: "utf8",
        env: {
          ...process.env,
          PATH: `${tmpDir}:${process.env.PATH ?? ""}`,
          STUB_RELEASE_JSON: jsonPath,
          GH_TOKEN: "test-token",
          REPO: "example/repo",
          TAG: "v0.10.43",
          VERSION: "0.10.43",
        },
      });
    };

    const publishedPartial = runStrict({
      isDraft: false,
      assets: [
        "latest.json",
        "latest.json.sig",
        "android-latest.json",
        "android-latest.json.sig",
        "ui-latest.json",
        "ui-latest.json.sig",
        "MeshAgent.app.tar.gz",
        "MeshAgent.app.tar.gz.sig",
        "MeshAgent_0.10.43_aarch64.dmg",
        "MeshAgent-v0.10.43-android-arm64.apk",
      ].map((name) => ({ name })),
    });
    assert.equal(publishedPartial.status, 0, publishedPartial.stderr);

    const incompleteDraft = runStrict({
      isDraft: true,
      assets: [
        "latest.json",
        "latest.json.sig",
        "android-latest.json",
        "android-latest.json.sig",
        "ui-latest.json",
        "ui-latest.json.sig",
      ].map((name) => ({ name })),
    });
    assert.notEqual(incompleteDraft.status, 0);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
