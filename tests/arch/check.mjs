#!/usr/bin/env node
// MeshAgent 架构边界与代码规范守卫（生产 Rust 红线由 Cargo [workspace.lints] + Clippy 原生强制）

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { checkFrontendRules, loadTypeScript, parseTs } from "./frontend.mjs";
import { getAccessPropName, unwrapExpr } from "./frontendHelpers.mjs";
import {
  extractRustEnumVariants,
  findCrossLayerImports,
  findCrossLayerPathAttrs,
  findInlineTestRanges,
  findTestSleepLines,
  hasForbiddenSqlx,
  isRustTestOnlyFile,
  maskRustNonCode,
  skipBalanced,
  stripInlineTests,
  stripRustComments,
} from "./rust.mjs";

const ROOT = process.cwd();
const DESKTOP_ONLY_CMDS = new Set([
  "mesh_local_hub_status",
  "mesh_start_local_hub",
  "mesh_open_external",
  "mesh_notify",
  "mesh_open_local_path",
  "mesh_open_workspace_editor",
  "mesh_begin_save_file",
  "mesh_write_save_file_chunk",
  "mesh_finish_save_file",
  "mesh_abort_save_file",
]);
const MOBILE_ONLY_CMDS = new Set(["mesh_sync_notify_prefs", "mesh_set_active_session"]);
const errors = [];

function fail(rule, message) {
  errors.push(`[${rule}] ${message}`);
}

function walkFiles(dir, predicate, out = []) {
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (
      entry.name === "node_modules" ||
      entry.name === "target" ||
      entry.name === "dist" ||
      entry.name === "dist-electron" ||
      entry.name === ".git" ||
      (entry.name === "gen" && dir.endsWith("src-tauri"))
    ) {
      continue;
    }
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walkFiles(full, predicate, out);
    else if (predicate(full)) out.push(full);
  }
  return out;
}

function rel(file) {
  return path.relative(ROOT, file).replaceAll(path.sep, "/");
}

// 1. 依托 cargo metadata 校验 Rust 包依赖白名单、版本号/MSRV/[lints] 单一真源与双端配置一致
function checkCargoAndConfigs() {
  const allowedDeps = {
    "crates/protocol/Cargo.toml": [],
    "crates/transport/Cargo.toml": [],
    "crates/transport/wss-relay/Cargo.toml": ["mesh-transport"],
    "crates/execution/Cargo.toml": [],
    "crates/providers/Cargo.toml": ["mesh-protocol", "mesh-execution"],
    "crates/connector/Cargo.toml": ["mesh-protocol", "mesh-transport"],
    "crates/updater/Cargo.toml": [],
    "crates/server/Cargo.toml": [
      "mesh-execution",
      "mesh-protocol",
      "mesh-transport",
      "mesh-providers",
    ],
    "clients/desktop/core/Cargo.toml": ["mesh-protocol", "mesh-connector", "mesh-updater"],
    "clients/mobile/src-tauri/Cargo.toml": ["mesh-protocol", "mesh-connector", "mesh-updater"],
    "tests/e2e/Cargo.toml": [
      "mesh-connector",
      "mesh-execution",
      "mesh-protocol",
      "mesh-server",
      "mesh-transport",
      "mesh-wss-relay",
    ],
  };

  const meta = JSON.parse(
    execFileSync("cargo", ["metadata", "--no-deps", "--format-version", "1"], {
      cwd: ROOT,
      encoding: "utf8",
    }),
  );

  const releaseVer = meta.metadata?.meshagent?.version;
  if (typeof releaseVer !== "string" || !SEMVER_RE.test(releaseVer)) {
    fail("version-sync", "根 Cargo.toml 缺少合法的 [workspace.metadata.meshagent].version");
  }

  let msrv = null;
  const seen = new Set();
  for (const pkg of meta.packages) {
    const manifestRel = rel(pkg.manifest_path);
    seen.add(manifestRel);
    if (!Object.prototype.hasOwnProperty.call(allowedDeps, manifestRel)) {
      fail("crate-dag", `工作区成员 ${manifestRel} 未在 crate-dag 白名单登记`);
      continue;
    }
    const allowed = allowedDeps[manifestRel];
    for (const dep of pkg.dependencies) {
      if (dep.name.startsWith("mesh-") && !allowed.includes(dep.name)) {
        fail(
          "crate-dag",
          `${manifestRel} 禁止依赖 ${dep.name}（仅允许: ${allowed.join(", ") || "无"}）`,
        );
      }
    }
    if (pkg.version !== "0.1.0") {
      fail("version-sync", `${manifestRel} 内部包版本必须固定为 0.1.0（当前: ${pkg.version}）`);
    }
    if (pkg.rust_version) msrv ??= pkg.rust_version;

    const raw = fs.readFileSync(pkg.manifest_path, "utf8");
    if (!/^version\.workspace\s*=\s*true\b/m.test(raw)) {
      fail("version-sync", `${manifestRel} 必须使用 version.workspace = true`);
    }
    if (!/^rust-version\.workspace\s*=\s*true\b/m.test(raw)) {
      fail("version-sync", `${manifestRel} 必须使用 rust-version.workspace = true`);
    }
    if (!/^\[lints\]\s*\n(?:[^\[]*?\n)?workspace\s*=\s*true\b/m.test(raw)) {
      fail("rust-workspace-lints", `${manifestRel} 必须声明 [lints] workspace = true`);
    }
  }
  for (const manifestRel of Object.keys(allowedDeps)) {
    if (!seen.has(manifestRel)) {
      fail("crate-dag", `crate-dag 白名单指向不存在的工作区成员 ${manifestRel}`);
    }
  }

  for (const file of [
    "clients/mobile/src-tauri/tauri.conf.json",
    "clients/package.json",
    "clients/desktop/package.json",
    "clients/mobile/package.json",
    "clients/ui/package.json",
  ]) {
    const json = JSON.parse(fs.readFileSync(path.join(ROOT, file), "utf8"));
    if (Object.prototype.hasOwnProperty.call(json, "version")) {
      fail("version-sync", `${file} 禁止重复声明 version 字段，请统一由根 Cargo.toml 继承`);
    }
  }

  const desktopMain = fs.readFileSync(
    path.join(ROOT, "clients/desktop/electron/main.ts"),
    "utf8",
  );
  const mobileTauri = JSON.parse(
    fs.readFileSync(path.join(ROOT, "clients/mobile/src-tauri/tauri.conf.json"), "utf8"),
  );
  if (!desktopMain.includes("frame-ancestors 'none'") || !mobileTauri.app?.security?.csp) {
    fail("config-sync", "桌面端 Electron 与移动端必须均声明严格 CSP 策略");
  }
  const updaterLib = fs.readFileSync(path.join(ROOT, "crates/updater/src/lib.rs"), "utf8");
  const embeddedKey = updaterLib.match(/EMBEDDED_PUBKEY:\s*&str\s*=\s*"([^"]+)"/)?.[1];
  if (!embeddedKey) {
    fail("config-sync", "crates/updater 缺少 EMBEDDED_PUBKEY 公钥声明");
  }

  if (msrv) {
    for (const docRel of ["README.md", "README.zh-CN.md"]) {
      const m = fs
        .readFileSync(path.join(ROOT, docRel), "utf8")
        .match(/Rust\s*(?:≥|>=)\s*(\d+\.\d+(?:\.\d+)?)/);
      if (!m || m[1] !== msrv) {
        fail("msrv-sync", `${docRel} Rust 版本声明与 Cargo.toml rust-version = "${msrv}" 不一致`);
      }
    }
  }

  checkBridgeIpcContract();
  checkTauriCommandContract();
}

function collectInvokedMeshCommands(
  root,
  ts,
  parseTs,
  fileRel,
  calleeNames,
  propNames = new Set(),
) {
  const sf = parseTs(
    ts,
    path.basename(fileRel),
    fs.readFileSync(path.join(root, fileRel), "utf8"),
  );
  const out = new Set();
  const visit = (node) => {
    let first = null;
    if (ts.isCallExpression(node)) {
      const callee = unwrapExpr(ts, node.expression);
      if (callee && ts.isIdentifier(callee) && calleeNames.has(callee.text)) {
        first = node.arguments[0];
      } else if (
        callee &&
        (ts.isPropertyAccessExpression(callee) ||
          ts.isElementAccessExpression(callee)) &&
        propNames.has(getAccessPropName(ts, callee))
      ) {
        first = node.arguments[0];
      }
    }
    const lit = first ? unwrapExpr(ts, first) : null;
    if (
      lit &&
      (ts.isStringLiteral(lit) || ts.isNoSubstitutionTemplateLiteral(lit)) &&
      /^mesh_[a-z0-9_]+$/.test(lit.text)
    ) {
      out.add(lit.text);
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  return out;
}

function checkBridgeIpcContract() {
  const bridgeRs = fs.readFileSync(path.join(ROOT, "crates/connector/src/bridge.rs"), "utf8");
  const updaterRs = fs.readFileSync(path.join(ROOT, "crates/updater/src/state.rs"), "utf8");
  const ifaceTs = fs.readFileSync(path.join(ROOT, "clients/ui/src/bridge/interface.ts"), "utf8");
  const tauriTs = fs.readFileSync(path.join(ROOT, "clients/ui/src/bridge/tauri.ts"), "utf8");

  const rustChan = bridgeRs.match(
    /\bpub\s+const\s+BRIDGE_EVENT_NAME\s*:\s*&str\s*=\s*"([^"]+)"/,
  )?.[1];
  const tsChan = ifaceTs.match(
    /\bexport\s+const\s+BRIDGE_EVENT_CHANNEL\s*=\s*["']([^"']+)["']/,
  )?.[1];
  if (!rustChan || rustChan !== tsChan) {
    fail("bridge-ipc-sync", `桥接事件通道名漂移：Rust="${rustChan}" != TS="${tsChan}"`);
  }
  if (!/\blisten\s*(?:<[^>]*>)?\s*\(\s*BRIDGE_EVENT_CHANNEL\b/.test(tauriTs)) {
    fail(
      "bridge-ipc-sync",
      "clients/ui/src/bridge/tauri.ts 必须通过 BRIDGE_EVENT_CHANNEL 监听桥接事件",
    );
  }

  const ts = loadTypeScript(ROOT);
  const sf = parseTs(ts, "interface.ts", ifaceTs);
  const tsKinds = new Set();
  for (const stmt of sf.statements) {
    if (ts.isTypeAliasDeclaration(stmt) && stmt.name.text === "BridgeEvent") {
      const visit = (node) => {
        if (
          ts.isPropertySignature(node) &&
          ts.isIdentifier(node.name) &&
          node.name.text === "kind" &&
          node.type &&
          ts.isLiteralTypeNode(node.type) &&
          ts.isStringLiteral(node.type.literal)
        ) {
          tsKinds.add(node.type.literal.text);
        }
        ts.forEachChild(node, visit);
      };
      visit(stmt.type);
    }
  }
  const bridgeKinds = extractRustEnumVariants(bridgeRs, "BridgeEventDto");
  const updaterKinds = extractRustEnumVariants(updaterRs, "UpdateBridgeEvent");
  if (!bridgeKinds || !updaterKinds || tsKinds.size === 0) {
    fail("bridge-ipc-sync", "无法解析 BridgeEventDto / UpdateBridgeEvent 或 TS BridgeEvent");
    return;
  }
  const rustKinds = new Set([...bridgeKinds, ...updaterKinds]);
  for (const k of rustKinds) {
    if (!tsKinds.has(k))
      fail("bridge-ipc-sync", `interface.ts BridgeEvent 缺少 Rust 事件 kind "${k}"`);
  }
  for (const k of tsKinds) {
    if (!rustKinds.has(k))
      fail("bridge-ipc-sync", `interface.ts BridgeEvent 包含 Rust 不存在的 kind "${k}"`);
  }
}

function extractGenerateHandlerAliases(code) {
  const aliases = [];
  for (const m of code.matchAll(/\buse\s+([^;]+);/g)) {
    const stmt = m[1];
    if (!/\btauri\s*::/.test(stmt)) continue;
    for (const am of stmt.matchAll(/\bgenerate_handler\s+as\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\b/g)) {
      if (am[1] !== "_") aliases.push(am[1]);
    }
  }
  return aliases;
}

export function extractTauriRegisteredCommands(rustSource) {
  const text = stripRustComments(rustSource);
  const aliases = extractGenerateHandlerAliases(text).map((a) =>
    a.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"),
  );
  const direct = /\b(?:(?:::)?\s*tauri\s*::\s*)?generate_handler\s*!\s*\[([\s\S]*?)\]/;
  const aliasRe =
    aliases.length > 0 ? new RegExp(`\\b(?:${aliases.join("|")})\\s*!\\s*\\[([\\s\\S]*?)\\]`) : null;
  const m = text.match(direct) ?? (aliasRe ? text.match(aliasRe) : null);
  return new Set(m ? [...m[1].matchAll(/\b(mesh_[a-z0-9_]+)\b/g)].map((x) => x[1]) : []);
}

function checkTauriCommandContract() {
  const ts = loadTypeScript(ROOT);
  const invoked = collectInvokedMeshCommands(
    ROOT,
    ts,
    parseTs,
    "clients/ui/src/bridge/tauri.ts",
    new Set(["invoke"]),
  );
  const mobileCmds = extractTauriRegisteredCommands(
    fs.readFileSync(path.join(ROOT, "clients/mobile/src-tauri/src/lib.rs"), "utf8"),
  );
  for (const cmd of invoked) {
    if (!DESKTOP_ONLY_CMDS.has(cmd) && !mobileCmds.has(cmd))
      fail("tauri-cmd-sync", `clients/mobile 缺少命令 ${cmd}`);
  }
  for (const cmd of mobileCmds) {
    if (DESKTOP_ONLY_CMDS.has(cmd))
      fail("tauri-cmd-sync", `clients/mobile 禁止注册另一端专属命令 ${cmd}`);
    else if (!invoked.has(cmd))
      fail("tauri-cmd-sync", `clients/mobile 注册了未调用的死命令 ${cmd}`);
  }

  const electronInvoked = collectInvokedMeshCommands(
    ROOT,
    ts,
    parseTs,
    "clients/ui/src/bridge/electron.ts",
    new Set(["call", "callLocal"]),
    new Set(["invoke"]),
  );
  const coreRpcSrc = stripRustComments(
    fs.readFileSync(path.join(ROOT, "clients/desktop/core/src/rpc.rs"), "utf8"),
  );
  const coreCmds = new Set(
    [...coreRpcSrc.matchAll(/"(mesh_[a-z0-9_]+)"\s*=>/g)].map((m) => m[1]),
  );
  for (const cmd of electronInvoked) {
    if (!coreCmds.has(cmd)) fail("desktop-rpc-sync", `clients/desktop/core/src/rpc.rs 缺少命令 ${cmd}`);
  }
  for (const cmd of coreCmds) {
    if (MOBILE_ONLY_CMDS.has(cmd))
      fail("desktop-rpc-sync", `clients/desktop/core/src/rpc.rs 禁止注册移动端专属命令 ${cmd}`);
  }
  const policy = fs.readFileSync(path.join(ROOT, "clients/desktop/electron/ipcPolicy.ts"), "utf8");
  const allowed = new Set([...policy.matchAll(/^  "(mesh_[a-z0-9_]+)",$/gm)].map((m) => m[1]));
  for (const cmd of electronInvoked) {
    if (!allowed.has(cmd)) fail("desktop-ipc-allowlist", `ipcPolicy.ts 缺少 ${cmd}`);
  }
  for (const cmd of allowed) {
    if (!electronInvoked.has(cmd)) fail("desktop-ipc-allowlist", `ipcPolicy.ts 放行了未使用的 ${cmd}`);
  }
}

export const SEMVER_RE =
  /^(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)(?:-(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;

export const FORBIDDEN_SQLX_RE = /\bsqlx\s*::|\buse\s+(?:::\s*)?sqlx\b|\bextern\s+crate\s+sqlx\b/;

const BANNED_LINT_RE =
  /(?<![A-Za-z0-9_])(?:warnings|unsafe_code)(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?:r#)?clippy\s*::\s*(?:r#)?(?:unwrap_used|expect_used|panic|todo|unimplemented|all|restriction)\b/;

function splitAttrArgs(text) {
  const parts = [];
  let start = 0;
  let depth = 0;
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (ch === "(" || ch === "[" || ch === "{") depth += 1;
    else if (ch === ")" || ch === "]" || ch === "}") depth -= 1;
    else if (ch === "," && depth === 0) {
      const seg = text.slice(start, i).trim();
      if (seg) parts.push(seg);
      start = i + 1;
    }
  }
  const tail = text.slice(start).trim();
  if (tail) parts.push(tail);
  return parts;
}

function metaHasLintBypass(metaText) {
  for (const item of splitAttrArgs(metaText)) {
    const cfgAttr = /^cfg_attr\s*\(/.exec(item);
    if (cfgAttr) {
      const openIdx = cfgAttr[0].length - 1;
      const closeIdx = skipBalanced(item, openIdx, "(", ")");
      const args = splitAttrArgs(item.slice(openIdx + 1, closeIdx - 1));
      if (args.slice(1).some(metaHasLintBypass)) return true;
      continue;
    }
    const lintAttr = /^(?:allow|expect)\s*\(/.exec(item);
    if (lintAttr) {
      const openIdx = lintAttr[0].length - 1;
      const closeIdx = skipBalanced(item, openIdx, "(", ")");
      if (BANNED_LINT_RE.test(item.slice(openIdx + 1, closeIdx - 1))) return true;
    }
  }
  return false;
}

/** 检测已遮罩注释与字符串的 Rust 代码中是否存在 allow/expect 绕过红线（支持嵌套括号与 cfg_attr）。 */
export function hasRustLintBypass(code) {
  for (let i = 0, n = code.length; i < n; ) {
    if (code[i] === "#") {
      let j = i + 1;
      while (j < n && /\s/.test(code[j])) j += 1;
      if (code[j] === "!") {
        j += 1;
        while (j < n && /\s/.test(code[j])) j += 1;
      }
      if (code[j] === "[") {
        const attrEnd = skipBalanced(code, j, "[", "]");
        if (metaHasLintBypass(code.slice(j + 1, attrEnd - 1))) return true;
        i = attrEnd;
        continue;
      }
    }
    i += 1;
  }
  return false;
}

// 2. 检查 server 内部三层单向隔离：[storage, workspace] -> sessions -> [team, gateway]
function checkServerLayers() {
  const rules = [
    {
      dir: "crates/server/src/storage",
      forbid: ["workspace", "sessions", "gateway", "team"],
      noSqlx: false,
    },
    {
      dir: "crates/server/src/workspace",
      forbid: ["storage", "sessions", "gateway", "team"],
      noSqlx: true,
    },
    { dir: "crates/server/src/sessions", forbid: ["gateway", "team"], noSqlx: true },
    { dir: "crates/server/src/gateway", forbid: ["team"], noSqlx: true },
    { dir: "crates/server/src/team", forbid: ["gateway"], noSqlx: true },
  ];

  for (const rule of rules) {
    const forbidSet = new Set(rule.forbid);
    for (const file of walkFiles(path.join(ROOT, rule.dir), (f) => f.endsWith(".rs"))) {
      const r = rel(file);
      if (isRustTestOnlyFile(r)) continue;
      const segs = r.slice("crates/server/src/".length).replace(/\.rs$/, "").split("/");
      if (segs[segs.length - 1] === "mod") segs.pop();
      const withoutTests = stripInlineTests(fs.readFileSync(file, "utf8"));
      const code = maskRustNonCode(withoutTests, true);
      const codeWithStrings = stripRustComments(withoutTests);
      for (const mod of findCrossLayerImports(code, segs.length, forbidSet)) {
        fail("server-layer", `${r} 禁止跨层引用 ${mod}（含 crate:: / super:: 路径）`);
      }
      for (const mod of findCrossLayerPathAttrs(codeWithStrings, r, forbidSet)) {
        fail("server-layer", `${r} 禁止通过 #[path = ...] 跨层引入 ${mod}`);
      }
      if (rule.noSqlx && hasForbiddenSqlx(code)) {
        fail("server-layer", `${r} 禁止绕过 storage 直接调用 sqlx`);
      }
    }
  }
}

// 3. 阻止生产 Rust 代码通过 #[allow/expect(warnings | clippy::...)] 绕过根 Cargo.toml deny 红线
function checkRustLintBypasses() {
  const rsFiles = [
    ...walkFiles(path.join(ROOT, "crates"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/desktop/core"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/mobile/src-tauri"), (f) => f.endsWith(".rs")),
  ].filter((f) => fs.existsSync(f));
  for (const file of rsFiles) {
    const r = rel(file);
    if (isRustTestOnlyFile(r)) continue;
    const code = maskRustNonCode(stripInlineTests(fs.readFileSync(file, "utf8")), true);
    if (hasRustLintBypass(code)) {
      fail(
        "rust-no-lint-bypass",
        `${r} 生产代码禁止通过 allow/expect(warnings/unsafe_code/clippy::...) 绕过红线`,
      );
    }
  }
}

// 4. 校验 KaTeX 与 rehype-katex 主次版本一致，防止 CSS 类名失配
function checkKatexAbiConsistency() {
  const lock = JSON.parse(fs.readFileSync(path.join(ROOT, "clients/package-lock.json"), "utf8"));
  const pkgs = lock.packages ?? {};
  const majorMinor = (v) => v?.match(/(\d+\.\d+)/)?.[1] ?? null;
  const rootVer = pkgs["node_modules/katex"]?.version;
  const nestedVer = pkgs["node_modules/rehype-katex/node_modules/katex"]?.version;
  const required = pkgs["node_modules/rehype-katex"]?.dependencies?.katex;
  if (!rootVer) {
    fail("katex-abi-sync", "clients/package-lock.json 缺少顶层 node_modules/katex");
    return;
  }
  if (nestedVer && majorMinor(nestedVer) !== majorMinor(rootVer)) {
    fail(
      "katex-abi-sync",
      `katex (${rootVer}) 与 rehype-katex 嵌套 katex (${nestedVer}) 主次版本不一致`,
    );
  }
  if (required && majorMinor(required) !== majorMinor(rootVer)) {
    fail("katex-abi-sync", `katex (${rootVer}) 与 rehype-katex 依赖范围 (${required}) 不兼容`);
  }
}

// 5. 检查 E2E 模块注册完整，且全仓 Rust 测试代码（含 *_support / 任意 #[cfg(...test...)] 块）禁止裸 sleep 同步
function checkTestHygiene() {
  const ui = path.join(ROOT, "clients/ui");
  const require = createRequire(path.join(ui, "package.json"));
  const manifest = require.resolve("vitest/package.json");
  const cli = path.resolve(path.dirname(manifest), require(manifest).bin.vitest);
  const files = JSON.parse(
    execFileSync(process.execPath, [cli, "list", "--filesOnly", "--json"], { cwd: ui, encoding: "utf8" }),
  );
  const collected = new Set(files.map(({ file }) => path.resolve(ui, file)));
  for (const file of walkFiles(ui, (f) => /\.(?:test|spec)\.[cm]?[jt]sx?$/.test(f))) {
    if (!collected.has(file)) fail("vitest-discovery", rel(file) + " 未被 Vitest 收集");
  }

  const e2eFiles = walkFiles(path.join(ROOT, "tests/e2e"), (f) => f.endsWith(".rs"));
  for (const file of e2eFiles) {
    if (path.basename(file) !== "main.rs") continue;
    const lines = fs.readFileSync(file, "utf8").split("\n");
    const dir = path.dirname(file);
    const mods = new Set(lines.map((line) => line.match(/^mod (\w+);/)?.[1]));
    for (const name of fs.readdirSync(dir)) {
      if (name.endsWith(".rs") && name !== "main.rs" && !mods.has(path.basename(name, ".rs"))) {
        fail("e2e-module", `${rel(file)} 未注册同目录的 ${name}`);
      }
    }
  }

  const rsFiles = new Set([
    ...e2eFiles,
    ...walkFiles(ROOT, (f) => f.endsWith("_smoke.rs")),
    ...walkFiles(path.join(ROOT, "crates"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/desktop/core"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/mobile/src-tauri"), (f) => f.endsWith(".rs")),
  ]);

  const scanSlice = (r, slice, startLine) => {
    for (const lineNo of findTestSleepLines(slice, startLine, r.includes("/src/"))) {
      fail("test-no-sleep", `${r}:${lineNo} 禁止固定等待，单测 interval 须使用虚拟时钟`);
    }
  };

  for (const file of rsFiles) {
    const r = rel(file);
    const src = fs.readFileSync(file, "utf8");
    const fullTestFile =
      r.startsWith("tests/e2e/") ||
      r.endsWith("_smoke.rs") ||
      r.endsWith("_support.rs") ||
      r.includes("/test_support/") ||
      isRustTestOnlyFile(r);
    if (fullTestFile) {
      scanSlice(r, src, 0);
      continue;
    }
    for (const [start, end] of findInlineTestRanges(src)) {
      const startLine = src.slice(0, start).split("\n").length - 1;
      scanSlice(r, src.slice(start, end), startLine);
    }
  }
}

const isEntrypoint =
  Boolean(process.argv[1]) &&
  fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url));

if (isEntrypoint) {
  checkCargoAndConfigs();
  checkServerLayers();
  checkRustLintBypasses();
  checkFrontendRules(ROOT, walkFiles, rel, fail);
  checkKatexAbiConsistency();
  checkTestHygiene();

  if (errors.length > 0) {
    console.error(`\n[MeshAgent 架构守卫] 发现 ${errors.length} 项违规：\n`);
    for (const err of errors) console.error(`  - ${err}`);
    console.error("");
    process.exit(1);
  }
  console.log("[MeshAgent 架构守卫] 全部边界与代码规范检查通过。");
}
