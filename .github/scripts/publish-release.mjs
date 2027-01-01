// 唯一的正式版本写入口。所有包来自当前工作流，未变化组件仅透传已签名清单。
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { inspectVersion, manifests, readDraft, runCmd } from "./plan-release.mjs";

export async function digest(file) {
  const hash = createHash("sha256");
  for await (const chunk of fs.createReadStream(file)) hash.update(chunk);
  return hash.digest("hex");
}

function verifySignature(file) {
  const source = fs.readFileSync("crates/updater/src/lib.rs", "utf8");
  const encoded = source.match(/pub const EMBEDDED_PUBKEY: &str = "([^"]+)"/)?.[1];
  const key = Buffer.from(encoded, "base64").toString("utf8").split("\n")[1];
  const sig = fs.readFileSync(file + ".sig", "utf8").trim();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "release-verify-"));
  try {
    const signature = path.join(tmp, "signature");
    fs.writeFileSync(
      signature,
      sig.startsWith("untrusted comment:") ? sig + "\n" : Buffer.from(sig, "base64"),
    );
    runCmd("minisign", ["-V", "-P", key, "-m", file, "-x", signature]);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

function checkManifest(plan, repo, kind, manifest, local, read) {
  const tag = plan["carry_" + kind + "_from"] || plan.tag;
  const version = tag.slice(1);
  if (manifest.version !== version) throw new Error(kind + " 清单版本不一致");
  const base = `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/`;
  const fresh = tag === plan.tag;
  let info = manifest;
  let asset;
  if (kind === "mac") {
    const platforms = Object.entries(manifest.platforms);
    if (platforms.length !== 1) throw new Error("Mac 平台数量异常");
    const [platform, entry] = platforms[0];
    info = entry;
    asset = "MeshAgent.app.tar.gz";
    const arch = { "darwin-aarch64": "aarch64", "darwin-x86_64": "x64" }[platform];
    if (
      !arch ||
      !info.signature ||
      (fresh &&
        (!local.has(`MeshAgent_${version.replaceAll("+", ".")}_${arch}.dmg`) ||
          info.signature !== read(asset + ".sig").trim()))
    )
      throw new Error("Mac 架构或归档签名不匹配");
  } else if (kind === "android") {
    if (manifest.tag !== tag) throw new Error("APK 标签不一致");
    asset = `MeshAgent-${tag.replaceAll("+", ".")}-android-arm64.apk`;
  } else {
    asset = `MeshAgent-ui-${tag.replaceAll("+", ".")}.tar.gz`;
    if (
      fresh &&
      (manifest.min_desktop_version !== plan.min_desktop_version ||
        manifest.min_android_version !== plan.min_android_version)
    )
      throw new Error("界面包兼容版本不一致");
  }
  if (info.url !== base + asset) throw new Error(kind + " 清单下载来源不匹配");
  if (
    fresh &&
    (info.size !== local.get(asset)?.size || (kind !== "mac" && info.sha256 !== local.get(asset)?.sha256))
  )
    throw new Error(kind + " 包大小或摘要不匹配");
}

async function verifiedFiles(plan, dir, repo, run, verify) {
  for (const [kind, file] of Object.entries(manifests)) {
    const from = plan["carry_" + kind + "_from"];
    if (from)
      run("gh", ["release", "download", from, "--pattern", file, "--pattern", file + ".sig", "--dir", dir]);
  }
  const files = fs.readdirSync(dir);
  const local = new Map();
  const read = (name) => fs.readFileSync(path.join(dir, name), "utf8");
  for (const required of plan.required_assets) {
    const matches = files.filter((f) => (required.endsWith("_?*.dmg") ? f.endsWith(".dmg") : f === required));
    if (matches.length !== 1) throw new Error("缺少或重复产物 " + required);
    const [name] = matches;
    const file = path.join(dir, name);
    const stat = fs.lstatSync(file);
    if (!stat.isFile() || !stat.size) throw new Error("无效文件 " + name);
    if (name.endsWith(".sig")) verify(file.slice(0, -4));
    local.set(name, { file, size: stat.size, sha256: await digest(file) });
  }
  if (local.size !== files.length) throw new Error("产物与计划不符");
  for (const [kind, name] of Object.entries(manifests))
    checkManifest(plan, repo, kind, JSON.parse(read(name)), local, read);
  for (const name of files.filter((f) => f.endsWith(".sha256"))) {
    const tar = name.slice(0, -7);
    if (read(name).trim() !== local.get(tar).sha256 + "  " + tar) throw new Error("中继包摘要不匹配");
  }
  return local;
}

export async function publish({ plan, dir, repo, sha, run = runCmd, verify = verifySignature }) {
  const { tag } = plan;
  if (!sha || sha !== plan.sha || tag !== "v" + plan.version) throw new Error("发版计划与提交不一致");
  const expected = await verifiedFiles(plan, dir, repo, run, verify);
  let draft = inspectVersion(tag, sha, run);
  if (!draft) {
    run("gh", [
      "release",
      "create",
      tag,
      "--draft",
      "--target",
      sha,
      "--title",
      "MeshAgent " + tag,
      "--generate-notes",
    ]);
    draft = readDraft(tag, sha, run);
  }
  run("gh", ["release", "upload", tag, ...Array.from(expected.values(), (v) => v.file), "--clobber"]);
  const assets = JSON.parse(
    run("gh", ["api", `repos/${repo}/releases/${draft.databaseId}/assets?per_page=100`]),
  );
  for (const { name, state, size, digest } of assets) {
    const file = expected.get(name);
    if (!file || state !== "uploaded" || size !== file.size || digest !== "sha256:" + file.sha256) {
      throw new Error("远端上传未完成、重复或摘要不符 " + name);
    }
    expected.delete(name);
  }
  if (expected.size) throw new Error("远端缺少 " + [...expected.keys()].join("、"));
  if (inspectVersion(tag, sha, run)?.databaseId !== draft.databaseId) throw new Error("草稿已变化");
  run("gh", ["release", "edit", tag, "--draft=false", "--latest"]);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === fs.realpathSync(process.argv[1])) {
  const { GITHUB_REPOSITORY: repo, GITHUB_SHA: sha, PLAN } = process.env;
  await publish({ plan: JSON.parse(PLAN), dir: "artifacts", repo, sha });
}
