#!/usr/bin/env node
// 按组件变更范围规划发版产物（单一真源）：
// 纯前端改版仅构建并发布 5MB 共享 UI 热更包并透传前序原生清单；原生代码改动时仅重编受影响平台。

import { readWorkspaceVersion } from "../../clients/mobile/scripts/run-tauri.mjs";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import process from "node:process";
import { fileURLToPath } from "node:url";

/** 剥离根 Cargo.toml 中 [workspace.metadata.meshagent].version 行，用于判断是否存在除升版外的配置变更。 */
export function stripWorkspaceVersionLine(toml) {
  let inRoot = true;
  let inMeta = false;
  return String(toml ?? "")
    .trim()
    .split(/\r?\n/)
    .map((line) => {
      const trimmed = line.trim();
      const sec = trimmed.match(/^\[([^\]]+)\](?:\s*#.*)?$/);
      if (sec) {
        inRoot = false;
        inMeta = sec[1].trim() === "workspace.metadata.meshagent";
        return line;
      }
      if (
        (inMeta && /^version\s*=\s*(?:"[^"]*"|'[^']*')/.test(trimmed)) ||
        (inRoot && /^workspace\.metadata\.meshagent\.version\s*=\s*(?:"[^"]*"|'[^']*')/.test(trimmed))
      ) {
        return "__MESH_VERSION_LINE__";
      }
      return line;
    })
    .join("\n");
}

export function hasNonVersionCargoTomlChanges(oldToml, newToml) {
  return stripWorkspaceVersionLine(oldToml) !== stripWorkspaceVersionLine(newToml);
}

/** 根据变动文件路径集合判定各发版产物是否需要重新构建。 */
export function classifyChangedFiles(files, nonVersionCargoChanged = false) {
  let ui = false;
  let mac = nonVersionCargoChanged;
  let android = nonVersionCargoChanged;
  let relay = nonVersionCargoChanged;

  for (const raw of files) {
    const f = String(raw ?? "")
      .trim()
      .replace(/^\/+/, "");
    if (!f) continue;

    if (f === "Cargo.lock" || f === "rust-toolchain.toml" || f === "crates/build_version.rs") {
      mac = true;
      android = true;
      relay = true;
      continue;
    }
    if (f === "clients/package-lock.json") {
      ui = true;
      mac = true;
      android = true;
      continue;
    }
    if (f === "clients/package.json") {
      mac = true;
      android = true;
      continue;
    }
    if (f.startsWith("clients/ui/")) {
      ui = true;
      continue;
    }
    if (f.startsWith("clients/desktop/")) {
      mac = true;
      continue;
    }
    if (f.startsWith("clients/mobile/")) {
      android = true;
      continue;
    }
    if (f.startsWith("crates/transport/")) {
      relay = true;
      mac = true;
      if (f.startsWith("crates/transport/src/") || f === "crates/transport/Cargo.toml") {
        android = true;
      }
      continue;
    }
    if (
      f.startsWith("crates/protocol/") ||
      f.startsWith("crates/connector/") ||
      f.startsWith("crates/updater/")
    ) {
      mac = true;
      android = true;
      continue;
    }
    if (
      f.startsWith("crates/execution/") ||
      f.startsWith("crates/providers/") ||
      f.startsWith("crates/server/")
    ) {
      mac = true;
    }
  }

  return { ui, mac, android, relay };
}

export const manifests = { mac: "latest.json", android: "android-latest.json", ui: "ui-latest.json" };

export function computeReleasePlan(opts) {
  const {
    version,
    tag,
    macInput = "",
    forceUi,
    forceMac,
    forceAndroid,
    forceRelay,
    prev = {},
    changed = {},
  } = opts;
  if (tag !== `v${version}`) throw new Error("标签与版本不一致");
  const assetVersion = version.replaceAll("+", ".");
  const assetTag = tag.replaceAll("+", ".");
  const uiTar = `MeshAgent-ui-v${assetVersion}.tar.gz`;
  const relayTar = `mesh-wss-relay-v${assetVersion}-linux-x86_64.tar.gz`;

  // 只根据本次提交和组件基线决定构建范围。草稿中同名文件不作为构建成功的证据。
  const wantMac = Boolean(macInput || forceMac || !prev.macVersion || changed.mac);
  const wantAndroid = Boolean(forceAndroid || !prev.androidVersion || changed.android);
  const wantRelay = Boolean(forceRelay || !prev.relayVersion || changed.relay);
  let wantUi = Boolean(forceUi || !prev.uiVersion || changed.ui);
  // 若所有源码均未命中（例如仅改文档后手动发版），至少产出新版 UI 包以保证版本推进可观测。
  if (!wantMac && !wantAndroid && !wantRelay && !wantUi) {
    wantUi = true;
  }

  const carryMacFrom = !wantMac && prev.macTag ? prev.macTag : "";
  const carryAndroidFrom = !wantAndroid && prev.androidTag ? prev.androidTag : "";
  const carryUiFrom = !wantUi && prev.uiTag ? prev.uiTag : "";

  const minDesktopVersion = wantMac ? version : prev.macVersion || version;
  const minAndroidVersion = wantAndroid ? version : prev.androidVersion || version;

  // 统一计算本次 Release 正式公开所需的权威资产列表。
  const requiredAssets = Object.values(manifests).flatMap((name) => [name, name + ".sig"]);
  if (wantMac) {
    requiredAssets.push(
      "MeshAgent.app.tar.gz",
      "MeshAgent.app.tar.gz.sig",
      `MeshAgent_${assetVersion}_?*.dmg`,
    );
  }
  if (wantAndroid) {
    requiredAssets.push(`MeshAgent-${assetTag}-android-arm64.apk`);
  }
  if (wantRelay) {
    requiredAssets.push(relayTar, `${relayTar}.sha256`);
  }
  if (wantUi) {
    requiredAssets.push(uiTar, `${uiTar}.sig`);
  }

  return {
    version,
    tag,
    mac_input: macInput,
    need_mac: wantMac,
    need_android: wantAndroid,
    need_relay: wantRelay,
    need_ui: wantUi,
    carry_mac_from: carryMacFrom,
    carry_android_from: carryAndroidFrom,
    carry_ui_from: carryUiFrom,
    min_desktop_version: minDesktopVersion,
    min_android_version: minAndroidVersion,
    required_assets: requiredAssets,
  };
}

export function runCmd(cmd, args) {
  if (cmd === "gh" && args[0] === "run" && args[1] === "watch") {
    execFileSync(cmd, args, { stdio: "inherit" });
    return;
  }
  return execFileSync(cmd, args, { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
}

function tryRunCmd(cmd, args) {
  try {
    return runCmd(cmd, args);
  } catch {
    return null;
  }
}

function gitTagExists(tag) {
  if (!tag) return false;
  return tryRunCmd("git", ["rev-parse", "--verify", "--quiet", `refs/tags/${tag}^{commit}`]) !== null;
}

function ensureGitTag(tag) {
  if (!tag) return false;
  if (gitTagExists(tag)) return true;
  tryRunCmd("git", ["fetch", "--no-tags", "origin", `refs/tags/${tag}:refs/tags/${tag}`]);
  return gitTagExists(tag);
}

function diffComponentAgainstTag(baseTag) {
  if (!ensureGitTag(baseTag)) return null;
  const raw = tryRunCmd("git", ["diff", "--name-only", `${baseTag}..HEAD`]);
  if (raw === null) return null;
  const files = raw ? raw.split(/\r?\n/).filter(Boolean) : [];
  let nonVersionCargoChanged = false;
  if (files.includes("Cargo.toml")) {
    const oldToml = tryRunCmd("git", ["show", `${baseTag}:Cargo.toml`]);
    const newToml = fs.readFileSync("Cargo.toml", "utf8");
    nonVersionCargoChanged = oldToml === null ? true : hasNonVersionCargoTomlChanges(oldToml, newToml);
  }
  return classifyChangedFiles(files, nonVersionCargoChanged);
}

function fetchPrevReleaseBaselines(repo, currentTag) {
  const repoArgs = repo ? ["--repo", repo] : [];
  const raw = runCmd("gh", [
    "release",
    "list",
    ...repoArgs,
    "--exclude-drafts",
    "--exclude-pre-releases",
    "--limit",
    "20",
    "--json",
    "tagName",
  ]);
  const list = JSON.parse(raw);
  const prevTags = list.map((r) => r.tagName).filter((t) => t && t !== currentTag);
  if (prevTags.length === 0) return {};

  const latestTag = prevTags[0];
  const prev = {};
  const downloadJson = (tag, assetName) => {
    const out = tryRunCmd("gh", ["release", "download", tag, ...repoArgs, "--pattern", assetName, "-O", "-"]);
    if (!out) return null;
    try {
      return JSON.parse(out);
    } catch {
      return null;
    }
  };

  const macManifest = downloadJson(latestTag, "latest.json");
  if (macManifest?.version) {
    prev.macVersion = String(macManifest.version).replace(/^[vV]/, "");
    prev.macTag = `v${prev.macVersion}`;
  }
  const androidManifest = downloadJson(latestTag, "android-latest.json");
  if (androidManifest?.version) {
    prev.androidVersion = String(androidManifest.version).replace(/^[vV]/, "");
    prev.androidTag = `v${prev.androidVersion}`;
  }
  const uiManifest = downloadJson(latestTag, "ui-latest.json");
  if (uiManifest?.version) {
    prev.uiVersion = String(uiManifest.version).replace(/^[vV]/, "");
    prev.uiTag = `v${prev.uiVersion}`;
  }

  // 查找最近包含 Linux WSS 中继产物的已发布版本标签。
  for (const tag of prevTags.slice(0, 10)) {
    const view = tryRunCmd("gh", ["release", "view", tag, ...repoArgs, "--json", "assets"]);
    if (!view) continue;
    try {
      const assets = JSON.parse(view).assets ?? [];
      if (assets.some((a) => /^mesh-wss-relay-v.*\.tar\.gz$/.test(a.name))) {
        prev.relayTag = tag;
        prev.relayVersion = tag.replace(/^[vV]/, "");
        break;
      }
    } catch {
      // ignore
    }
  }
  return prev;
}

// 远端标签可能是附注标签，优先取剥离后的提交。任何查询失败都中止。
export function inspectVersion(tag, sha, run = runCmd) {
  const ref = "refs/tags/" + tag;
  const refs = run("git", ["ls-remote", "origin", ref, ref + "^{}"]);
  const target = refs.split("\n").filter(Boolean).at(-1)?.split(/\s+/)[0];
  if (target && target !== sha) throw new Error("标签指向其他提交");
  const releases = JSON.parse(run("gh", ["release", "list", "--limit", "100", "--json", "tagName,isDraft"]));
  const entry = releases.find((r) => r.tagName === tag);
  if (!entry && target) return readDraft(tag, sha, run);
  if (!entry) return null;
  if (entry.isDraft !== true) throw new Error("该版本已公开，请递增版本号");
  return readDraft(tag, sha, run);
}

export function readDraft(tag, sha, run = runCmd) {
  const draft = JSON.parse(
    run("gh", ["release", "view", tag, "--json", "tagName,isDraft,targetCommitish,databaseId"]),
  );
  if (
    draft.isDraft !== true ||
    draft.tagName !== tag ||
    draft.targetCommitish !== sha ||
    !Number.isSafeInteger(draft.databaseId)
  ) {
    throw new Error("草稿状态或目标提交不匹配");
  }
  return draft;
}

export function waitForCi(sha, run = runCmd) {
  const fields = "databaseId,headSha,conclusion";
  const [ci] = JSON.parse(
    run("gh", [
      "run",
      "list",
      "--workflow",
      "ci.yml",
      "--branch",
      "main",
      "--commit",
      sha,
      "--event",
      "push",
      "--limit",
      "1",
      "--json",
      fields,
    ]),
  );
  if (ci?.headSha !== sha || !Number.isSafeInteger(ci.databaseId)) throw new Error("找不到该提交的 CI");
  const id = String(ci.databaseId);
  if (!ci.conclusion) run("gh", ["run", "watch", id, "--exit-status", "--compact"]);
  const result = JSON.parse(run("gh", ["run", "view", id, "--json", fields]));
  if (result.headSha !== sha || result.conclusion !== "success") throw new Error("该提交的 CI 未通过");
}

function main() {
  if (process.argv.includes("--ci")) return waitForCi(process.env.GITHUB_SHA);
  const version = readWorkspaceVersion();
  const tag = `v${version}`;
  const sha = runCmd("git", ["rev-parse", "HEAD"]);
  if (process.env.GITHUB_SHA && process.env.GITHUB_SHA !== sha) throw new Error("提交与工作流不一致");
  if (process.env.GITHUB_REF_TYPE === "tag" && process.env.GITHUB_REF_NAME !== tag)
    throw new Error("标签与版本不匹配");
  inspectVersion(tag, sha);
  const macInput = process.env.MAC_INPUT || "";
  if (macInput && !new RegExp(`^mac-input-${sha}-[0-9a-f]{64}$`).test(macInput)) {
    throw new Error("本机 Mac 输入与提交不匹配");
  }
  const prev = fetchPrevReleaseBaselines(process.env.GITHUB_REPOSITORY, tag);
  const diffs = new Map();
  const changed = {};
  for (const component of ["mac", "android", "relay", "ui"]) {
    const base = prev[component + "Tag"];
    if (!diffs.has(base)) diffs.set(base, diffComponentAgainstTag(base));
    changed[component] = diffs.get(base)?.[component] ?? true;
  }
  const flag = (key) => ["true", "1"].includes(process.env[key]);
  const plan = computeReleasePlan({
    version,
    tag,
    macInput,
    prev,
    changed,
    forceUi: flag("FORCE_UI"),
    forceMac: flag("FORCE_MAC"),
    forceAndroid: flag("FORCE_ANDROID"),
    forceRelay: flag("FORCE_RELAY"),
  });
  if (process.argv.includes("--local-check-mac")) {
    console.log(plan.need_mac ? sha : "skip");
    return;
  }
  const lines = Object.entries(plan)
    .filter(([, v]) => !Array.isArray(v))
    .map(([k, v]) => `${k}=${v}`);
  lines.push(`plan=${JSON.stringify({ ...plan, sha })}`);
  fs.appendFileSync(process.env.GITHUB_OUTPUT, lines.join("\n") + "\n");
}

if (process.argv[1] && fileURLToPath(import.meta.url) === fs.realpathSync(process.argv[1])) main();
