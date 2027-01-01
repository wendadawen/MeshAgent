import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import test from "node:test";
import { createHash } from "node:crypto";
import { computeReleasePlan, waitForCi } from "./plan-release.mjs";
import { publish } from "./publish-release.mjs";

const sha = "a".repeat(40);
const repo = "example/project";
const hash = (data) => createHash("sha256").update(data).digest("hex");

function fixture(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-release-"));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const plan = {
    ...computeReleasePlan({
      version: "1.0.1",
      tag: "v1.0.1",
      changed: { ui: true },
      prev: {
        macVersion: "1.0.0",
        macTag: "v1.0.0",
        androidVersion: "0.9.9",
        androidTag: "v0.9.9",
        relayVersion: "0.9.9",
      },
    }),
    sha,
  };
  const data = new Map();
  const write = (name, body) => {
    data.set(name, body);
    fs.writeFileSync(path.join(dir, name), body);
  };
  const url = (tag, name) => `https://github.com/${repo}/releases/download/${tag}/${name}`;
  const ui = "MeshAgent-ui-v1.0.1.tar.gz";
  write(ui, "ui");
  write(ui + ".sig", hash("ui"));
  write(
    "ui-latest.json",
    JSON.stringify({
      version: "1.0.1",
      min_desktop_version: "1.0.0",
      min_android_version: "0.9.9",
      url: url(plan.tag, ui),
      size: 2,
      sha256: hash("ui"),
    }),
  );
  write("ui-latest.json.sig", hash(data.get("ui-latest.json")));
  const source = {
    "v1.0.0": [
      "latest.json",
      {
        version: "1.0.0",
        platforms: { "darwin-aarch64": { url: url("v1.0.0", "MeshAgent.app.tar.gz"), signature: "sig" } },
      },
    ],
    "v0.9.9": [
      "android-latest.json",
      {
        version: "0.9.9",
        tag: "v0.9.9",
        size: 3,
        sha256: hash("apk"),
        url: url("v0.9.9", "MeshAgent-v0.9.9-android-arm64.apk"),
      },
    ],
  };
  const state = { draft: true, sha, tagSha: sha, log: [], mutate: () => {} };
  const run = (cmd, args) => {
    state.log.push([cmd, ...args].join(" "));
    if (cmd === "git" && args[0] === "ls-remote")
      return state.tagSha ? state.tagSha + "\trefs/tags/" + plan.tag : "";
    assert.equal(cmd, "gh");
    const [op, action, tag] = args;
    if (op === "api") {
      const assets = [...data].map(([name, body]) => ({
        name,
        state: "uploaded",
        size: body.length,
        digest: "sha256:" + hash(body),
      }));
      state.mutate(assets);
      return JSON.stringify(assets);
    }
    assert.equal(op, "release");
    const meta = { tagName: plan.tag, isDraft: state.draft, targetCommitish: state.sha, databaseId: 12 };
    switch (action) {
      case "list":
        return JSON.stringify(state.absent ? [] : [meta]);
      case "create":
        assert.ok(args.includes("--draft"));
        assert.equal(args[args.indexOf("--target") + 1], sha);
        state.absent = false;
        if (state.conflict) throw new Error("创建失败");
        return "";
      case "view":
        return JSON.stringify(meta);
      case "download": {
        const [name, manifest] = source[tag];
        write(name, JSON.stringify(manifest));
        write(name + ".sig", hash(data.get(name)));
        return "";
      }
      case "upload":
      case "edit":
        return "";
      default:
        assert.fail(args.join(" "));
    }
  };
  const verify = (file) => assert.equal(fs.readFileSync(file + ".sig", "utf8"), hash(fs.readFileSync(file)));
  const execute = () => publish({ plan, dir, repo, sha, run, verify });
  return { state, execute, write, source, plan };
}

test("纯界面热更校验两端旧清单及本次归档，上传后只公开一次", async (t) => {
  const { state, execute } = fixture(t);
  await execute();
  assert.equal(state.log.filter((l) => l.startsWith("gh release edit")).length, 1);
  assert.ok(state.log.at(-1).includes("--draft=false"));
});

for (const [label, mutate] of Object.entries({
  零字节: (a) => (a[0].size = 0),
  未传完: (a) => (a[0].state = "starter"),
  重复资产: (a) => a.push(a[0]),
  摘要不符: (a) => (a[0].digest = "sha256:" + hash("other")),
  缺失: (a) => a.pop(),
}))
  test(label + "不能公开", async (t) => {
    const { state, execute } = fixture(t);
    state.mutate = mutate;
    await assert.rejects(execute());
    assert.ok(state.log.some((l) => l.startsWith("gh api")));
    assert.ok(!state.log.some((l) => l.startsWith("gh release edit")));
  });

for (const [label, change] of Object.entries({
  已公开: (f) => (f.state.draft = false),
  标签冲突: (f) => (f.state.tagSha = "b".repeat(40)),
  草稿属于旧提交: (f) => (f.state.sha = "b".repeat(40)),
  清单签名失效: (f) => f.write("ui-latest.json.sig", "bad"),
  透传版本错配: (f) => (f.source["v1.0.0"][1].version = "1.0.1"),
  透传来源错配: (f) => (f.source["v0.9.9"][1].url = "https://example.org/other.apk"),
  包与签名同时替换但清单未更新: (f) => {
    const tar = "MeshAgent-ui-v1.0.1.tar.gz";
    f.write(tar, "xy");
    f.write(tar + ".sig", hash("xy"));
  },
}))
  test(label + "禁止上传", async (t) => {
    const f = fixture(t);
    change(f);
    await assert.rejects(f.execute());
    assert.ok(!f.state.log.some((l) => /release (upload|edit)/.test(l)));
  });

test("CI 等待同一提交，失败、无结果和旧提交均拒绝", () => {
  for (const headSha of [sha, "b".repeat(40)]) {
    for (const conclusion of ["failure", "success", null]) {
      const run = (_, args) => {
        const entry = { headSha, conclusion, databaseId: 42 };
        return JSON.stringify(args[1] === "list" ? [entry] : entry);
      };
      if (headSha === sha && conclusion === "success") waitForCi(sha, run);
      else assert.throws(() => waitForCi(sha, run));
    }
  }
  assert.throws(() => waitForCi(sha, () => "[]"));
});

test("全平台产物与清单、Mac 架构、APK 大小和中继摘要同步", async (t) => {
  const { write, plan, state, execute } = fixture(t);
  Object.assign(plan, computeReleasePlan({ version: plan.version, tag: plan.tag }));
  const base = `https://github.com/${repo}/releases/download/${plan.tag}/`;
  function signed(file, body) {
    write(file, body);
    write(file + ".sig", hash(body));
  }
  const tar = "MeshAgent.app.tar.gz";
  signed(tar, "mac");
  write("MeshAgent_1.0.1_aarch64.dmg", "dmg");
  const apk = "MeshAgent-v1.0.1-android-arm64.apk";
  write(apk, "apk");
  const ui = "MeshAgent-ui-v1.0.1.tar.gz";
  signed(
    "ui-latest.json",
    JSON.stringify({
      version: plan.version,
      min_desktop_version: plan.version,
      min_android_version: plan.version,
      url: base + ui,
      size: 2,
      sha256: hash("ui"),
    }),
  );
  const relay = "mesh-wss-relay-v1.0.1-linux-x86_64.tar.gz";
  write(relay, "relay");
  write(relay + ".sha256", "bad");
  function mac(arch) {
    signed(
      "latest.json",
      JSON.stringify({
        version: plan.version,
        platforms: { [arch]: { url: base + tar, signature: hash("mac"), size: 3 } },
      }),
    );
  }
  function android(size) {
    signed(
      "android-latest.json",
      JSON.stringify({ version: plan.version, tag: plan.tag, url: base + apk, size, sha256: hash("apk") }),
    );
  }
  mac("darwin-x86_64");
  android(1);
  await assert.rejects(execute(), /架构/);
  mac("darwin-aarch64");
  await assert.rejects(execute(), /大小/);
  android(3);
  await assert.rejects(execute(), /中继/);
  write(relay + ".sha256", hash("relay") + "  " + relay + "\n");
  await execute();
  assert.equal(state.log.filter((l) => l.startsWith("gh release edit")).length, 1);
});

test("本机输入只写独立草稿，云端核对提交和两个包的内容", async (t) => {
  const { stage, downloadInput } = await import("./mac-input.mjs");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "mesh-input-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const dest = path.join(root, "artifacts");
  for (const dir of [dest, "macos", "dmg"]) fs.mkdirSync(path.resolve(root, dir));
  const tar = path.join(root, "macos", "MeshAgent.app.tar.gz");
  const dmg = path.join(root, "dmg", "MeshAgent_1.0.1_aarch64.dmg");
  fs.writeFileSync(tar, "mac");
  fs.writeFileSync(dmg, "dmg");
  const version = "1.0.1";
  let input = null;
  let dispatched = false;
  let dirty = false;
  function run(cmd, args) {
    const [op, action, tag] = args;
    if (cmd.endsWith("/mesh-server")) return version;
    if (cmd === "git") {
      if (op === "rev-parse") return sha;
      if (op === "status") return dirty ? "M source" : "";
      return tag === "refs/heads/main" ? sha + "\trefs/heads/main" : "";
    }
    assert.equal(cmd, "gh");
    if (op === "workflow") {
      assert.equal(args.at(-1), "mac_input=" + input);
      dispatched = true;
      return;
    }
    if (action === "list") return "[]";
    if (action === "create") {
      assert.ok(args.includes("--draft"));
      assert.ok(!args.includes("--clobber"));
      assert.match(tag, /^mac-input-a{40}-[0-9a-f]{64}$/);
      input = tag;
      return;
    }
    assert.equal(tag, input);
    if (action === "view")
      return JSON.stringify({ tagName: input, targetCommitish: sha, isDraft: true, databaseId: 5 });
    if (action === "download") {
      for (const file of [tar, dmg]) fs.copyFileSync(file, path.join(dest, path.basename(file)));
      return;
    }
    assert.fail(args.join(" "));
  }
  dirty = true;
  await assert.rejects(stage({ dir: root, version, sha, run }), /未提交/);
  dirty = false;
  await stage({ dir: root, version, sha, run });
  assert.equal(dispatched, true);
  const options = { tag: input, sha, version, dir: dest, run };
  await downloadInput(options);
  await assert.rejects(downloadInput({ ...options, sha: "b".repeat(40) }), /不匹配/);
  fs.writeFileSync(dmg, "other");
  await assert.rejects(downloadInput(options), /摘要/);
  fs.writeFileSync(dmg, "dmg");
  fs.writeFileSync(tar, "other");
  await assert.rejects(downloadInput(options), /摘要/);
});

test("首次创建只写草稿，创建冲突不得继续上传", async (t) => {
  for (const conflict of [false, true]) {
    const { state, execute } = fixture(t);
    Object.assign(state, { absent: true, conflict, tagSha: "" });
    if (conflict) await assert.rejects(execute(), /创建失败/);
    else await execute();
    assert.equal(
      state.log.some((line) => line.startsWith("gh release upload")),
      !conflict,
    );
    assert.equal(
      state.log.some((line) => line.startsWith("gh release edit")),
      !conflict,
    );
  }
});
