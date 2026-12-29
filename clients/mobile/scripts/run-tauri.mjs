// 本地执行移动端 Tauri 命令时自动从根 Cargo.toml [workspace.metadata.meshagent] 注入真实版本号。

import { spawn } from "node:child_process";
import { readFileSync, realpathSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const SEMVER_RE =
  /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;

const DEFAULT_CARGO_TOML = fileURLToPath(new URL("../../../Cargo.toml", import.meta.url));

/** 从根 Cargo.toml 解析 `[workspace.metadata.meshagent].version` 单一真源并校验 SemVer。 */
export function readWorkspaceVersion(cargoTomlPath = DEFAULT_CARGO_TOML) {
  const content = readFileSync(cargoTomlPath, "utf8");
  let inSection = false;
  for (const rawLine of content.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    if (line.startsWith("[")) {
      inSection = /^\[workspace\.metadata\.meshagent\]\s*(?:#.*)?$/.test(line);
      continue;
    }
    const inlineMatch = line.match(/^workspace\.metadata\.meshagent\.version\s*=\s*(.+)$/);
    const sectionMatch = inSection ? line.match(/^version\s*=\s*(.+)$/) : null;
    const rawValue = (inlineMatch?.[1] ?? sectionMatch?.[1])?.trim();
    if (!rawValue) continue;
    const quoted = rawValue.match(/^(?:"([^"]*)"|'([^']*)')\s*(?:#.*)?$/);
    const version = quoted?.[1] ?? quoted?.[2] ?? "";
    if (!SEMVER_RE.test(version)) {
      throw new Error(`根 Cargo.toml 版本号格式非法: ${rawValue}`);
    }
    return version;
  }
  throw new Error(`无法从 ${cargoTomlPath} 读取 [workspace.metadata.meshagent].version`);
}

/** 仅在首个 `"--"` 之前的 Tauri 参数段检查并注入 `--config {"version":...}`，避免被透传进子命令。 */
export function buildTauriArgs(args, version) {
  const sepIndex = args.indexOf("--");
  const head = sepIndex === -1 ? args : args.slice(0, sepIndex);
  const tail = sepIndex === -1 ? [] : args.slice(sepIndex);
  const hasConfig = head.some(
    (arg) =>
      arg === "--config" ||
      arg === "-c" ||
      arg.startsWith("--config=") ||
      arg.startsWith("-c="),
  );
  if (hasConfig) return [...args];
  return [...head, "--config", JSON.stringify({ version }), ...tail];
}

/** 直接解析 `@tauri-apps/cli` 的 JS 入口路径，配合 `process.execPath` 避免 Windows `shell: true`。 */
export function resolveTauriCliEntry(resolveFn = createRequire(import.meta.url).resolve) {
  const pkgPath = resolveFn("@tauri-apps/cli/package.json");
  const pkg = JSON.parse(readFileSync(pkgPath, "utf8"));
  const binRel = typeof pkg.bin === "string" ? pkg.bin : pkg.bin?.tauri;
  if (!binRel || typeof binRel !== "string") {
    throw new Error(`无法从 ${pkgPath} 解析 @tauri-apps/cli 可执行入口`);
  }
  return path.resolve(path.dirname(pkgPath), binRel);
}

function isCliEntrypoint(argv1, moduleUrl) {
  if (!argv1) return false;
  try {
    return pathToFileURL(realpathSync(path.resolve(argv1))).href === moduleUrl;
  } catch {
    return pathToFileURL(path.resolve(argv1)).href === moduleUrl;
  }
}

if (isCliEntrypoint(process.argv[1], import.meta.url)) {
  const version = readWorkspaceVersion();
  const fullArgs = buildTauriArgs(process.argv.slice(2), version);
  const cliEntry = resolveTauriCliEntry();
  const child = spawn(process.execPath, [cliEntry, ...fullArgs], {
    stdio: "inherit",
  });
  child.on("error", (err) => {
    process.stderr.write(`启动 tauri CLI 失败: ${err.message}\n`);
    process.exit(1);
  });
  child.on("exit", (code, signal) => {
    if (signal) process.kill(process.pid, signal);
    process.exit(code ?? 1);
  });
}
