#!/usr/bin/env node
// 本机变更范围快检（~15-25s）：跑架构守卫与格式检查，并按 git 改动路径仅回归受影响的包与端。
// 全量回归由 `make test` 与 GitHub CI 兜底。

import { execFileSync, spawn } from "node:child_process";
import process from "node:process";

function runSync(cmd, args) {
  execFileSync(cmd, args, { stdio: "inherit" });
}

function runAsync(cmd, args) {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, { stdio: "inherit" });
    child.on("error", reject);
    child.on("exit", (code, signal) => {
      if (code === 0) resolve();
      else reject(new Error(`${cmd} ${args.join(" ")} 失败（code=${code}, signal=${signal}）`));
    });
  });
}

function collectChangedFiles() {
  const out = new Set();
  const addLines = (args) => {
    try {
      const text = execFileSync("git", args, { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] });
      for (const line of text.split(/\r?\n/)) {
        const s = line.trim();
        if (s) out.add(s);
      }
    } catch {
      // ignore
    }
  };
  addLines(["diff", "--name-only", "origin/main...HEAD"]);
  addLines(["diff", "--name-only"]);
  addLines(["diff", "--name-only", "--cached"]);
  addLines(["ls-files", "--others", "--exclude-standard"]);
  return [...out];
}

const CRATE_MAP = [
  ["crates/protocol/", "mesh-protocol"],
  ["crates/transport/wss-relay/", "mesh-wss-relay"],
  ["crates/transport/", "mesh-transport"],
  ["crates/execution/", "mesh-execution"],
  ["crates/providers/", "mesh-providers"],
  ["crates/connector/", "mesh-connector"],
  ["crates/updater/", "mesh-updater"],
  ["crates/server/", "mesh-server"],
  ["clients/desktop/core/", "mesh-desktop-core"],
  ["clients/mobile/src-tauri/", "mesh-mobile"],
  ["clients/tauri_shared.rs", "mesh-mobile"],
];

async function main() {
  const files = collectChangedFiles();
  console.log(`[check-fast] 检测到 ${files.length} 个变动文件`);

  // 1. 始终执行极速架构守卫与格式检查（~3s）
  runSync("node", ["tests/arch/check.mjs"]);
  const touchUi = files.some((f) => f.startsWith("clients/ui/"));
  const touchDesktopElectron = files.some((f) => f.startsWith("clients/desktop/electron/") || f.startsWith("clients/desktop/scripts/"));
  const touchMobileScripts = files.some((f) => f.startsWith("clients/mobile/scripts/") || f.startsWith("clients/mobile/android-src/"));
  const touchReleaseScripts = files.some((f) => f.startsWith(".github/scripts/"));
  const crates = new Set();
  for (const f of files) {
    for (const [prefix, crate] of CRATE_MAP) {
      if (f === prefix || f.startsWith(prefix)) {
        crates.add(crate);
        break;
      }
    }
  }
  const touchRust = crates.size > 0 || files.includes("Cargo.lock");

  if (touchUi) runSync("npm", ["--prefix", "clients/ui", "run", "fmt:check"]);
  if (touchRust) runSync("cargo", ["fmt", "--all", "--", "--check"]);

  const tasks = [];
  if (touchReleaseScripts) {
    tasks.push(runAsync("node", ["--test", ".github/scripts/*.test.mjs"]));
  }
  if (touchMobileScripts) {
    tasks.push(runAsync("node", ["--test", "clients/mobile/scripts/*.test.mjs"]));
  }
  if (touchDesktopElectron) {
    tasks.push(
      runAsync("npm", ["--prefix", "clients/desktop", "run", "check"]).then(() =>
        runAsync("npm", ["--prefix", "clients/desktop", "run", "test:electron"]),
      ),
    );
  }
  if (touchUi) {
    tasks.push(
      runAsync("npm", ["--prefix", "clients/ui", "run", "check"]).then(() =>
        runAsync("npm", ["--prefix", "clients/ui", "test"]),
      ),
    );
  }
  if (crates.size > 0) {
    const pkgArgs = [...crates].flatMap((c) => ["-p", c]);
    tasks.push(
      runAsync("cargo", ["clippy", "--locked", ...pkgArgs, "--all-targets", "--", "-D", "warnings"]).then(() =>
        runAsync("cargo", ["test", "--locked", ...pkgArgs, "--lib"]),
      ),
    );
  }

  if (tasks.length === 0) {
    console.log("[check-fast] 无源码受影响，快速门禁已通过。");
    return;
  }
  await Promise.all(tasks);
  console.log("[check-fast] 全部受影响检查与单测通过。");
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : String(err));
  process.exit(1);
});
