// 本机包使用独立的临时草稿。临时名绑定提交及两份文件内容，正式草稿只有最终发布任务写入。
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { inspectVersion, readDraft, runCmd } from "./plan-release.mjs";
import { digest } from "./publish-release.mjs";

export async function inputTag(sha, files) {
  const hash = createHash("sha256");
  for (const file of files) hash.update(path.basename(file)).update(await digest(file));
  return `mac-input-${sha}-${hash.digest("hex")}`;
}

const archive = "MeshAgent.app.tar.gz";

function dmgFile(dir, version) {
  const names = fs.readdirSync(dir).filter((f) => f.endsWith(".dmg"));
  const prefix = "MeshAgent_" + version.replaceAll("+", ".") + "_";
  if (names.length !== 1 || !["aarch64", "x64"].some((a) => names[0] === prefix + a + ".dmg"))
    throw new Error("DMG 名称或版本不正确");
  return path.join(dir, names[0]);
}

export async function stage({ dir, version, sha, run = runCmd }) {
  if (run("git", ["rev-parse", "HEAD"]) !== sha || run("git", ["status", "--porcelain"]))
    throw new Error("本机提交已改变或存在未提交文件");
  if (!run("git", ["ls-remote", "origin", "refs/heads/main"]).startsWith(sha + "\t"))
    throw new Error("本机提交与远端 main 不一致");
  inspectVersion("v" + version, sha, run);
  const mac = path.join(dir, "macos");
  const actual = run(path.join(mac, "MeshAgent.app/Contents/Resources/bin/mesh-server"), ["--version"]);
  if (actual !== version) throw new Error("内置后台版本不一致");
  const files = [path.join(mac, archive), dmgFile(path.join(dir, "dmg"), version)];
  const tag = await inputTag(sha, files);
  run("gh", [
    "release",
    "create",
    tag,
    "--target",
    sha,
    "--draft",
    "--title",
    "Mac 输入 " + sha,
    "--notes",
    "仅用于云端签名",
    ...files,
  ]);
  readDraft(tag, sha, run);
  run("gh", ["workflow", "run", "release.yml", "--ref", "main", "-f", "mac_input=" + tag]);
}

export async function downloadInput({ tag, sha, version, dir, run = runCmd }) {
  readDraft(tag, sha, run);
  run("gh", ["release", "download", tag, "--pattern", archive, "--pattern", "*.dmg", "--dir", dir]);
  const files = [path.join(dir, archive), dmgFile(dir, version)];
  if (tag !== (await inputTag(sha, files))) throw new Error("本机输入的提交或摘要不匹配");
}

if (process.argv[1] && fileURLToPath(import.meta.url) === fs.realpathSync(process.argv[1])) {
  const { TARGET_DIR, VERSION: version, MAC_INPUT: tag, GITHUB_SHA: sha } = process.env;
  if (process.argv[2] === "--download") {
    await downloadInput({ tag, sha, version, dir: "artifacts" });
  } else if (process.argv[2] === "--clean") {
    readDraft(tag, sha);
    runCmd("gh", ["release", "delete", tag, "--yes"]);
  } else {
    await stage({ dir: path.join(TARGET_DIR, "release/bundle"), version, sha: process.argv[2] });
  }
}
