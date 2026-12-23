#!/usr/bin/env node
// MeshAgent 架构边界与代码规范守卫（生产 Rust 红线由 Cargo [workspace.lints] + Clippy 原生强制）

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { checkFrontendRules, checkTauriCommandContract, loadTypeScript } from "./frontend.mjs";

const ROOT = process.cwd();
const MAX_FILE_LINES = 600;
const CODE_EXTS = [".rs", ".ts", ".tsx", ".css", ".mjs", ".sh", ".kt"];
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

function stripRustComments(src) {
  return src.replace(/\/\*[\s\S]*?\*\/|\/\/[^\n]*/g, (m) => m.replace(/[^\n]/g, " "));
}

function stripInlineTests(src) {
  const m = src.match(/^#\[cfg\(test\)\]\s*(?:\n\s*#\[[^\]]*\]\s*)*\n?\s*mod\s+tests\b/m);
  return m ? src.slice(0, m.index) : src;
}

function isRustTestOnlyFile(relPath) {
  return (
    relPath.includes("/tests/") || relPath.endsWith("/tests.rs") || relPath.endsWith("_tests.rs")
  );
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
    "crates/server/Cargo.toml": ["mesh-execution", "mesh-protocol", "mesh-transport", "mesh-providers"],
    "clients/desktop/src-tauri/Cargo.toml": ["mesh-protocol", "mesh-connector", "mesh-updater"],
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
  if (typeof releaseVer !== "string" || !/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(releaseVer)) {
    fail("version-sync", `根 Cargo.toml 缺少合法的 [workspace.metadata.meshagent].version`);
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
        fail("crate-dag", `${manifestRel} 禁止依赖 ${dep.name}（仅允许: ${allowed.join(", ") || "无"}）`);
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
    "clients/desktop/src-tauri/tauri.conf.json",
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

  const desktopTauri = JSON.parse(
    fs.readFileSync(path.join(ROOT, "clients/desktop/src-tauri/tauri.conf.json"), "utf8"),
  );
  const mobileTauri = JSON.parse(
    fs.readFileSync(path.join(ROOT, "clients/mobile/src-tauri/tauri.conf.json"), "utf8"),
  );
  if (desktopTauri.app?.security?.csp !== mobileTauri.app?.security?.csp) {
    fail("config-sync", "桌面端与移动端 tauri.conf.json 的 app.security.csp 不一致");
  }
  const updaterLib = fs.readFileSync(path.join(ROOT, "crates/updater/src/lib.rs"), "utf8");
  const embeddedKey = updaterLib.match(/EMBEDDED_PUBKEY:\s*&str\s*=\s*"([^"]+)"/)?.[1];
  if (!embeddedKey || embeddedKey !== desktopTauri.plugins?.updater?.pubkey) {
    fail("config-sync", "crates/updater EMBEDDED_PUBKEY 与桌面端 tauri.conf.json 更新公钥不一致");
  }

  if (msrv) {
    for (const docRel of ["README.md", "README.zh-CN.md"]) {
      const m = fs.readFileSync(path.join(ROOT, docRel), "utf8").match(/Rust\s*(?:≥|>=)\s*(\d+\.\d+(?:\.\d+)?)/);
      if (!m || m[1] !== msrv) {
        fail("msrv-sync", `${docRel} Rust 版本声明与 Cargo.toml rust-version = "${msrv}" 不一致`);
      }
    }
  }

  checkBridgeIpcContract();
}

function extractRustEnumVariants(src, enumName) {
  const code = stripRustComments(stripInlineTests(src));
  const m = code.match(new RegExp(`\\bpub\\s+enum\\s+${enumName}(?:<[^>]*>)?\\s*\\{`));
  if (!m) return null;
  let i = m.index + m[0].length;
  let depth = 1;
  while (i < code.length && depth > 0) {
    if (code[i] === "{") depth += 1;
    else if (code[i] === "}") depth -= 1;
    i += 1;
  }
  const body = code.slice(m.index + m[0].length, i - 1);
  const variants = new Set();
  let cur = 0;
  let brk = 0;
  for (let p = 0; p < body.length; ) {
    const ch = body[p];
    if (ch === "[") {
      brk += 1;
      p += 1;
    } else if (ch === "]") {
      brk -= 1;
      p += 1;
    } else if (ch === "{" || ch === "(") {
      cur += 1;
      p += 1;
    } else if (ch === "}" || ch === ")") {
      cur -= 1;
      p += 1;
    } else if (cur === 0 && brk === 0 && /[A-Z]/.test(ch)) {
      let end = p + 1;
      while (end < body.length && /[A-Za-z0-9_]/.test(body[end])) end += 1;
      const name = body.slice(p, end).replace(/([a-z0-9])([A-Z])/g, "$1_$2").toLowerCase();
      variants.add(name);
      p = end;
    } else {
      p += 1;
    }
  }
  return variants;
}

function checkBridgeIpcContract() {
  const bridgeRs = fs.readFileSync(path.join(ROOT, "crates/connector/src/bridge.rs"), "utf8");
  const updaterRs = fs.readFileSync(path.join(ROOT, "crates/updater/src/state.rs"), "utf8");
  const ifaceTs = fs.readFileSync(path.join(ROOT, "clients/ui/src/bridge/interface.ts"), "utf8");
  const tauriTs = fs.readFileSync(path.join(ROOT, "clients/ui/src/bridge/tauri.ts"), "utf8");

  const rustChan = bridgeRs.match(/\bpub\s+const\s+BRIDGE_EVENT_NAME\s*:\s*&str\s*=\s*"([^"]+)"/)?.[1];
  const tsChan = ifaceTs.match(/\bexport\s+const\s+BRIDGE_EVENT_CHANNEL\s*=\s*["']([^"']+)["']/)?.[1];
  if (!rustChan || rustChan !== tsChan) {
    fail("bridge-ipc-sync", `桥接事件通道名漂移：Rust="${rustChan}" != TS="${tsChan}"`);
  }
  if (!/\blisten\s*(?:<[^>]*>)?\s*\(\s*BRIDGE_EVENT_CHANNEL\b/.test(tauriTs)) {
    fail("bridge-ipc-sync", "clients/ui/src/bridge/tauri.ts 必须通过 BRIDGE_EVENT_CHANNEL 监听桥接事件");
  }

  const ts = loadTypeScript(ROOT);
  const sf = ts.createSourceFile("interface.ts", ifaceTs, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS);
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
    if (!tsKinds.has(k)) fail("bridge-ipc-sync", `interface.ts BridgeEvent 缺少 Rust 事件 kind "${k}"`);
  }
  for (const k of tsKinds) {
    if (!rustKinds.has(k)) fail("bridge-ipc-sync", `interface.ts BridgeEvent 包含 Rust 不存在的 kind "${k}"`);
  }
}

// 2. 检查 server 内部三层单向隔离：[storage, workspace] -> sessions -> [team, gateway]
function checkServerLayers() {
  const rules = [
    { dir: "crates/server/src/storage", forbid: ["workspace", "sessions", "gateway", "team"], noSqlx: false },
    { dir: "crates/server/src/workspace", forbid: ["storage", "sessions", "gateway", "team"], noSqlx: false },
    { dir: "crates/server/src/sessions", forbid: ["gateway", "team"], noSqlx: true },
    { dir: "crates/server/src/gateway", forbid: ["team"], noSqlx: true },
    { dir: "crates/server/src/team", forbid: ["gateway"], noSqlx: true },
  ];

  for (const rule of rules) {
    for (const file of walkFiles(path.join(ROOT, rule.dir), (f) => f.endsWith(".rs"))) {
      const r = rel(file);
      if (isRustTestOnlyFile(r)) continue;
      const code = stripRustComments(stripInlineTests(fs.readFileSync(file, "utf8")));
      for (const mod of rule.forbid) {
        const directRe = new RegExp(`\\bcrate::${mod}\\b`);
        const groupRe = new RegExp(`\\bcrate::\\{[^}]*\\b${mod}\\b`);
        if (directRe.test(code) || groupRe.test(code)) {
          fail("server-layer", `${r} 禁止引用 crate::${mod}`);
        }
      }
      if (rule.noSqlx && /\bsqlx::/.test(code)) {
        fail("server-layer", `${r} 禁止绕过 storage 直接调用 sqlx`);
      }
    }
  }
}

// 3. 检查全仓任意代码文件总行数 ≤ 600
function checkFileSizes() {
  for (const dir of ["crates", "clients", "tests"]) {
    const files = walkFiles(path.join(ROOT, dir), (f) => CODE_EXTS.some((ext) => f.endsWith(ext)));
    for (const file of files) {
      const r = rel(file);
      if (r.startsWith("clients/ui/src/protocol/generated/")) continue;
      const lineCount = fs.readFileSync(file, "utf8").split("\n").length;
      if (lineCount > MAX_FILE_LINES) {
        fail("file-size", `${r} 共 ${lineCount} 行，超过上限 ${MAX_FILE_LINES} 行`);
      }
    }
  }
}

// 4. 阻止生产 Rust 代码通过 #[allow/expect(clippy::...)] 绕过根 Cargo.toml deny 规则（unsafe/todo/too_many_arguments 已由 forbid 锁死）
function checkRustLintBypasses() {
  const rsFiles = [
    ...walkFiles(path.join(ROOT, "crates"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/desktop/src-tauri"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/mobile/src-tauri"), (f) => f.endsWith(".rs")),
    path.join(ROOT, "clients/tauri_shared.rs"),
  ].filter((f) => fs.existsSync(f));
  const bypassRe =
    /#!?\[[^\]]*\b(?:allow|expect)\s*\([^)]*clippy::(?:unwrap_used|expect_used|panic|all|restriction)\b/;
  for (const file of rsFiles) {
    const r = rel(file);
    if (isRustTestOnlyFile(r)) continue;
    const code = stripRustComments(stripInlineTests(fs.readFileSync(file, "utf8")));
    if (bypassRe.test(code)) {
      fail("rust-no-lint-bypass", `${r} 生产代码禁止通过 allow/expect(clippy::...) 绕过崩溃红线`);
    }
  }
}

// 5. 校验 KaTeX 与 rehype-katex 主次版本一致，防止 CSS 类名失配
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
    fail("katex-abi-sync", `katex (${rootVer}) 与 rehype-katex 嵌套 katex (${nestedVer}) 主次版本不一致`);
  }
  if (required && majorMinor(required) !== majorMinor(rootVer)) {
    fail("katex-abi-sync", `katex (${rootVer}) 与 rehype-katex 依赖范围 (${required}) 不兼容`);
  }
}

// 6. 检查 E2E 模块注册完整，且全仓 Rust 测试代码禁止裸 sleep 同步
function checkTestHygiene() {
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
    ...walkFiles(path.join(ROOT, "clients/desktop/src-tauri"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/mobile/src-tauri"), (f) => f.endsWith(".rs")),
  ]);
  const inlineTestRe = /^#\[cfg\(test\)\]\s*(?:\n\s*#\[[^\]]*\]\s*)*\n?\s*mod\s+tests\b/m;
  for (const file of rsFiles) {
    const r = rel(file);
    const src = fs.readFileSync(file, "utf8");
    const fullTestFile =
      r.startsWith("tests/e2e/") || r.endsWith("_smoke.rs") || isRustTestOnlyFile(r);
    let checkStartLine = 0;
    let slice = src;
    if (!fullTestFile) {
      const m = src.match(inlineTestRe);
      if (!m || m.index === undefined) continue;
      checkStartLine = src.slice(0, m.index).split("\n").length - 1;
      slice = src.slice(m.index);
    }
    const rawLines = slice.split("\n");
    const codeLines = stripRustComments(slice).split("\n");
    for (let i = 0; i < codeLines.length; i += 1) {
      if (/\bsleep\s*\(/.test(codeLines[i] ?? "") && !(rawLines[i] ?? "").includes("allow-sleep:")) {
        fail("test-no-sleep", `${r}:${checkStartLine + i + 1} 禁止在 Rust 测试中使用固定 sleep`);
      }
    }
  }
}

checkCargoAndConfigs();
checkServerLayers();
checkFileSizes();
checkRustLintBypasses();
checkFrontendRules(ROOT, walkFiles, rel, fail);
checkTauriCommandContract(ROOT, fail);
checkKatexAbiConsistency();
checkTestHygiene();

if (errors.length > 0) {
  console.error(`\n[MeshAgent 架构守卫] 发现 ${errors.length} 项违规：\n`);
  for (const err of errors) console.error(`  - ${err}`);
  console.error("");
  process.exit(1);
}
console.log("[MeshAgent 架构守卫] 全部边界与代码规范检查通过。");
