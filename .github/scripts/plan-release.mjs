#!/usr/bin/env node
// 按组件变更范围规划发版产物（单一真源）：
// 纯前端改版仅构建并发布 5MB 共享 UI 热更包并透传前序原生清单；原生代码改动时仅重编受影响平台。

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import process from "node:process";
import { fileURLToPath } from "node:url";

/** 剥离根 Cargo.toml 中 [workspace.metadata.meshagent].version 行，用于判断是否存在除升版外的配置变更。 */
export function stripWorkspaceVersionLine(toml) {
  let inRoot = true;
  let inMeta = false;
  return String(toml ?? "")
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
    const f = String(raw ?? "").trim().replace(/^\/+/, "");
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
    if (f === "clients/tauri_shared.rs" || f.startsWith("clients/mobile/")) {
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

function hasExact(list, name) {
  return list.includes(name);
}

function hasDmg(list, version, assetVersion) {
  return list.some(
    (n) =>
      (n.startsWith(`MeshAgent_${version}_`) || n.startsWith(`MeshAgent_${assetVersion}_`)) &&
      n.endsWith(".dmg"),
  );
}

/** 结合前序组件基线、本次变更与已有草稿产物，计算本次发版的权威执行计划与必需资产清单。 */
export function computeReleasePlan(opts) {
  const {
    version,
    tag,
    macMode = "auto",
    forceUi = false,
    forceMac = false,
    forceAndroid = false,
    forceRelay = false,
    isDraft = true,
    existingAssets = [],
    prev = {},
    changed = {},
  } = opts;

  const assetVersion = version.replaceAll("+", ".");
  const assetTag = tag.replaceAll("+", ".");

  const hasMacRaw =
    hasDmg(existingAssets, version, assetVersion) && hasExact(existingAssets, "MeshAgent.app.tar.gz");
  const hasMacSigned =
    hasMacRaw &&
    hasExact(existingAssets, "MeshAgent.app.tar.gz.sig") &&
    hasExact(existingAssets, "latest.json") &&
    hasExact(existingAssets, "latest.json.sig");

  const uiTar = `MeshAgent-ui-v${assetVersion}.tar.gz`;
  const hasUiSigned =
    hasExact(existingAssets, uiTar) &&
    hasExact(existingAssets, `${uiTar}.sig`) &&
    hasExact(existingAssets, "ui-latest.json") &&
    hasExact(existingAssets, "ui-latest.json.sig");

  const hasAndroidSigned =
    (hasExact(existingAssets, `MeshAgent-${tag}-android-arm64.apk`) ||
      hasExact(existingAssets, `MeshAgent-${assetTag}-android-arm64.apk`)) &&
    hasExact(existingAssets, "android-latest.json") &&
    hasExact(existingAssets, "android-latest.json.sig");

  const relayTar = `mesh-wss-relay-v${assetVersion}-linux-x86_64.tar.gz`;
  const hasRelayBuilt =
    (hasExact(existingAssets, `mesh-wss-relay-v${version}-linux-x86_64.tar.gz`) ||
      hasExact(existingAssets, relayTar)) &&
    (hasExact(existingAssets, `mesh-wss-relay-v${version}-linux-x86_64.tar.gz.sha256`) ||
      hasExact(existingAssets, `${relayTar}.sha256`));

  // 决定每个组件本次发版是否需要新产物（与是否由当前 workflow 执行解耦，保证 required_assets 唯一一致）。
  let wantMac = Boolean(forceMac || !prev.macVersion || changed.mac || hasMacRaw);
  let wantAndroid = Boolean(forceAndroid || !prev.androidVersion || changed.android);
  let wantRelay = Boolean(forceRelay || !prev.relayVersion || changed.relay);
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
  const requiredAssets = ["latest.json", "latest.json.sig", "android-latest.json", "android-latest.json.sig", "ui-latest.json", "ui-latest.json.sig"];
  if (wantMac) {
    requiredAssets.push("MeshAgent.app.tar.gz", "MeshAgent.app.tar.gz.sig", `MeshAgent_${assetVersion}_?*.dmg`);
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

  // 计算当前 workflow run 需要调度的 job。
  let needMac = false;
  let needMacSign = false;
  let needAndroid = false;
  let needRelay = false;
  let needUi = false;

  if (macMode === "sign_only") {
    if (isDraft || !hasMacSigned) {
      if (hasMacRaw && (forceMac || !hasMacSigned)) needMacSign = true;
    }
    needAndroid = Boolean(forceAndroid && !hasAndroidSigned);
    needRelay = Boolean(forceRelay && !hasRelayBuilt);
    needUi = Boolean(forceUi && !hasUiSigned);
  } else {
    if (wantMac) {
      if (macMode === "cloud" || forceMac) {
        if (forceMac || !hasMacSigned) needMac = true;
      } else if (!hasMacSigned) {
        if (hasMacRaw) needMacSign = true;
        else needMac = true;
      }
    }
    if (wantAndroid && (forceAndroid || !hasAndroidSigned)) needAndroid = true;
    if (wantRelay && (forceRelay || !hasRelayBuilt)) needRelay = true;
    if (wantUi && (forceUi || !hasUiSigned)) needUi = true;
  }

  return {
    version,
    tag,
    want_mac: wantMac,
    want_android: wantAndroid,
    want_relay: wantRelay,
    want_ui: wantUi,
    need_mac: needMac,
    need_mac_sign: needMacSign,
    need_android: needAndroid,
    need_relay: needRelay,
    need_ui: needUi,
    carry_mac_from: carryMacFrom,
    carry_android_from: carryAndroidFrom,
    carry_ui_from: carryUiFrom,
    min_desktop_version: minDesktopVersion,
    min_android_version: minAndroidVersion,
    has_mac_raw: hasMacRaw,
    has_mac_signed: hasMacSigned,
    required_assets: requiredAssets,
  };
}

function runCmd(cmd, args) {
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
  const raw = tryRunCmd("gh", [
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
  if (!raw) return {};
  let list;
  try {
    list = JSON.parse(raw);
  } catch {
    return {};
  }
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

function readCargoVersion() {
  const toml = fs.readFileSync("Cargo.toml", "utf8");
  let inRoot = true;
  let inMeta = false;
  for (const raw of toml.split(/\r?\n/)) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const sec = line.match(/^\[([^\]]+)\](?:\s*#.*)?$/);
    if (sec) {
      inRoot = false;
      inMeta = sec[1].trim() === "workspace.metadata.meshagent";
      continue;
    }
    const kv = inMeta
      ? line.match(/^version\s*=\s*(?:"([^"]+)"|'([^']+)')(?:\s*#.*)?$/)
      : inRoot
        ? line.match(/^workspace\.metadata\.meshagent\.version\s*=\s*(?:"([^"]+)"|'([^']+)')(?:\s*#.*)?$/)
        : null;
    const v = kv?.[1] ?? kv?.[2];
    if (v) return v;
  }
  throw new Error("无法从根 Cargo.toml 读取 [workspace.metadata.meshagent].version");
}

function main() {
  const args = process.argv.slice(2);
  const localCheckMac = args.includes("--local-check-mac");
  const planOutIdx = args.indexOf("--plan-out");
  const planOutPath = planOutIdx >= 0 ? args[planOutIdx + 1] : null;
  const ghOutIdx = args.indexOf("--github-output");
  const ghOutPath = ghOutIdx >= 0 ? args[ghOutIdx + 1] : process.env.GITHUB_OUTPUT || null;

  const version = process.env.VERSION?.trim() || readCargoVersion();
  const tag = process.env.TAG?.trim() || `v${version}`;
  const repo = process.env.REPO?.trim() || "";
  const macMode = process.env.MAC_MODE?.trim() || "auto";
  const boolEnv = (k) => process.env[k] === "true" || process.env[k] === "1";

  const prev = fetchPrevReleaseBaselines(repo, tag);
  const macDiff = diffComponentAgainstTag(prev.macTag);
  const androidDiff = diffComponentAgainstTag(prev.androidTag);
  const relayDiff = diffComponentAgainstTag(prev.relayTag);
  const uiDiff = diffComponentAgainstTag(prev.uiTag);

  const changed = {
    mac: macDiff ? macDiff.mac : true,
    android: androidDiff ? androidDiff.android : true,
    relay: relayDiff ? relayDiff.relay : true,
    ui: uiDiff ? uiDiff.ui : true,
  };

  if (localCheckMac) {
    const forceMac = boolEnv("FORCE_MAC");
    const needMac = Boolean(forceMac || !prev.macVersion || changed.mac);
    process.stdout.write(
      JSON.stringify({
        version,
        tag,
        prev_mac_tag: prev.macTag || null,
        need_mac: needMac,
        changed,
      }) + "\n",
    );
    return;
  }

  const existingAssets = (process.env.EXISTING_ASSETS || "")
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean);
  const isDraft = process.env.IS_DRAFT !== "false";

  const plan = computeReleasePlan({
    version,
    tag,
    macMode,
    forceUi: boolEnv("FORCE_UI"),
    forceMac: boolEnv("FORCE_MAC"),
    forceAndroid: boolEnv("FORCE_ANDROID"),
    forceRelay: boolEnv("FORCE_RELAY"),
    isDraft,
    existingAssets,
    prev,
    changed,
  });

  if (planOutPath) {
    fs.writeFileSync(planOutPath, `${JSON.stringify(plan, null, 2)}\n`);
  }
  if (ghOutPath) {
    const lines = [
      `version=${plan.version}`,
      `tag=${plan.tag}`,
      `mac_mode=${macMode}`,
      `force_mac=${boolEnv("FORCE_MAC") ? "true" : "false"}`,
      `want_mac=${plan.want_mac}`,
      `want_android=${plan.want_android}`,
      `want_relay=${plan.want_relay}`,
      `want_ui=${plan.want_ui}`,
      `need_mac=${plan.need_mac}`,
      `need_mac_sign=${plan.need_mac_sign}`,
      `need_android=${plan.need_android}`,
      `need_relay=${plan.need_relay}`,
      `need_ui=${plan.need_ui}`,
      `carry_mac_from=${plan.carry_mac_from}`,
      `carry_android_from=${plan.carry_android_from}`,
      `carry_ui_from=${plan.carry_ui_from}`,
      `min_desktop_version=${plan.min_desktop_version}`,
      `min_android_version=${plan.min_android_version}`,
      `has_mac_raw=${plan.has_mac_raw}`,
      `has_mac_signed=${plan.has_mac_signed}`,
    ];
    fs.appendFileSync(ghOutPath, `${lines.join("\n")}\n`);
  }
  if (!ghOutPath && !planOutPath) {
    process.stdout.write(`${JSON.stringify(plan, null, 2)}\n`);
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === fs.realpathSync(process.argv[1])) {
  main();
}
