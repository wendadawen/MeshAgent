import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { buildTauriArgs, readWorkspaceVersion } from "./run-tauri.mjs";

test("readWorkspaceVersion 从根 Cargo.toml 读取真实 SemVer 并拒绝非法配置", () => {
  const version = readWorkspaceVersion();
  assert.match(version, /^\d+\.\d+\.\d+/);
  assert.notEqual(version, "0.1.0");

  const dir = mkdtempSync(path.join(tmpdir(), "mesh-run-tauri-"));
  try {
    const valid = path.join(dir, "valid.toml");
    writeFileSync(valid, '[workspace.metadata.meshagent]\nversion = "1.2.3-beta.1" # note\n');
    assert.equal(readWorkspaceVersion(valid), "1.2.3-beta.1");

    const inline = path.join(dir, "inline.toml");
    writeFileSync(inline, "workspace.metadata.meshagent.version = '2.0.0'\n");
    assert.equal(readWorkspaceVersion(inline), "2.0.0");

    const bad = path.join(dir, "bad.toml");
    writeFileSync(bad, '[workspace.metadata.meshagent]\nversion = "not-semver"\n');
    assert.throws(() => readWorkspaceVersion(bad), /格式非法/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("buildTauriArgs 仅在未传入 --config 时注入版本覆盖", () => {
  assert.deepEqual(buildTauriArgs(["android", "build", "--apk"], "0.10.8"), [
    "android",
    "build",
    "--apk",
    "--config",
    '{"version":"0.10.8"}',
  ]);
  const explicit = ["android", "init", "--config", '{"version":"9.9.9"}'];
  assert.deepEqual(buildTauriArgs(explicit, "0.10.8"), explicit);
  const inlineEq = ["android", "dev", '--config={"version":"9.9.9"}'];
  assert.deepEqual(buildTauriArgs(inlineEq, "0.10.8"), inlineEq);
  const shortFlag = ["android", "dev", "-c", '{"version":"9.9.9"}'];
  assert.deepEqual(buildTauriArgs(shortFlag, "0.10.8"), shortFlag);

  // `--` 之后的参数透传给子命令：必须把 `--config` 插在 `--` 之前，且 `--` 之后的 `--config` 不得抑制注入。
  assert.deepEqual(buildTauriArgs(["android", "build", "--", "--release"], "0.10.8"), [
    "android",
    "build",
    "--config",
    '{"version":"0.10.8"}',
    "--",
    "--release",
  ]);
  assert.deepEqual(
    buildTauriArgs(["android", "build", "--", "--config", "other"], "0.10.8"),
    ["android", "build", "--config", '{"version":"0.10.8"}', "--", "--config", "other"],
  );
  assert.deepEqual(
    buildTauriArgs(["android", "build", "-c", '{"version":"9.9.9"}', "--", "--release"], "0.10.8"),
    ["android", "build", "-c", '{"version":"9.9.9"}', "--", "--release"],
  );
  const scriptSrc = readFileSync(new URL("./run-tauri.mjs", import.meta.url), "utf8");
  const scriptCode = scriptSrc.replace(/\/\*[\s\S]*?\*\/|\/\/.*$/gm, "");
  assert.doesNotMatch(scriptCode, /shell\s*:/);
  assert.match(scriptCode, /process\.execPath/);
});

test("初始化成功后和开发、构建前均同步原生桥", async () => {
  const { runAndroid } = await import("./run-tauri.mjs");
  for (const cmd of ["init", "dev", "build"]) {
    const calls = [];
    await runAndroid(["android", cmd], async ([name, sub]) => calls.push(name === "icon" ? name : sub), () => calls.push("patch"));
    assert.deepEqual(calls, cmd === "init" ? ["init", "icon", "patch"] : ["patch", cmd]);
  }
  await assert.rejects(runAndroid(["android", "init"], async () => {throw Error("失败")}, () => assert.fail()), /失败/);
});
