#!/usr/bin/env node
// MeshAgent 架构边界与代码规范检查脚本

import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { pathToFileURL } from "node:url";
import { checkFrontendRules, checkTauriCommandContract } from "./frontend.mjs";
import { scanTsSource } from "./uiAnalysis.mjs";
import { loadTypeScript } from "./uiImports.mjs";
import {
  checkRustHygieneSource,
  checkServerLayerSource,
  hasWorkspaceLints,
  parseCargoMeshDependencies,
  parseToml,
  stripRustTestSection,
  stripRustTriviaAndLiterals,
} from "./rust.mjs";

export { stripRustTestSection };

const ROOT = process.cwd();
const errors = [];

const MAX_FILE_LINES = 600;
const CODE_EXTS = [".rs", ".ts", ".tsx", ".css", ".mjs", ".sh", ".kt"];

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
    if (entry.isDirectory()) {
      walkFiles(full, predicate, out);
    } else if (predicate(full)) {
      out.push(full);
    }
  }
  return out;
}

function rel(file) {
  return path.relative(ROOT, file).replaceAll(path.sep, "/");
}

function readWorkspaceMembers(root = ROOT) {
  const rootCargo = fs.readFileSync(path.join(root, "Cargo.toml"), "utf8");
  const doc = parseToml(rootCargo);
  return Array.isArray(doc.workspace?.members)
    ? doc.workspace.members.filter((m) => typeof m === "string")
    : [];
}

// 1. 检查 Rust 包级单向依赖白名单（并动态核对根 Cargo.toml 全部 workspace members 均已登记）
function checkCrateDag() {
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

  const members = readWorkspaceMembers();
  if (members.length === 0) {
    fail("crate-dag", "无法从根 Cargo.toml 解析 [workspace].members");
  }
  for (const member of members) {
    const manifestRel = `${member}/Cargo.toml`;
    if (!Object.prototype.hasOwnProperty.call(allowedDeps, manifestRel)) {
      fail("crate-dag", `根 Cargo.toml 的成员 ${manifestRel} 未在 crate-dag 白名单登记`);
    }
  }

  for (const [manifestRel, allowed] of Object.entries(allowedDeps)) {
    const full = path.join(ROOT, manifestRel);
    if (!fs.existsSync(full)) {
      fail("crate-dag", `crate-dag 白名单指向不存在的包清单 ${manifestRel}`);
      continue;
    }
    const deps = parseCargoMeshDependencies(fs.readFileSync(full, "utf8"));
    for (const dep of deps) {
      if (!allowed.includes(dep)) {
        fail("crate-dag", `${manifestRel} 禁止依赖 ${dep}（仅允许: ${allowed.join(", ") || "无"}）`);
      }
    }
  }
}

// 2. 检查 server 内部三层单向隔离
function checkServerLayers() {
  const rules = [
    {
      dir: "crates/server/src/storage",
      forbidModules: ["workspace", "sessions", "gateway", "team"],
      forbidSqlx: false,
      desc: "storage 底座禁止依赖 workspace/sessions/gateway/team",
    },
    {
      dir: "crates/server/src/workspace",
      forbidModules: ["storage", "sessions", "gateway", "team"],
      forbidSqlx: false,
      desc: "workspace 底座禁止依赖 storage/sessions/gateway/team",
    },
    {
      dir: "crates/server/src/sessions",
      forbidModules: ["gateway", "team"],
      forbidSqlx: true,
      desc: "sessions 核心禁止反向依赖 gateway/team 或绕过 Store 直接调用 sqlx",
    },
    {
      dir: "crates/server/src/gateway",
      forbidModules: ["team"],
      forbidSqlx: true,
      desc: "gateway 入口禁止直接依赖 team 或绕过 Store 调用 sqlx",
    },
    {
      dir: "crates/server/src/team",
      forbidModules: ["gateway"],
      forbidSqlx: true,
      desc: "team 编排层禁止反向依赖 gateway 或绕过 Store 调用 sqlx",
    },
  ];

  for (const rule of rules) {
    const files = walkFiles(path.join(ROOT, rule.dir), (f) => f.endsWith(".rs"));
    for (const file of files) {
      checkServerLayerSource(fs.readFileSync(file, "utf8"), rel(file), rule, fail);
    }
  }
}

// 3. 检查全仓库所有代码文件体量（含测试与样式，一律 ≤ 600 行）
function checkFileSizes() {
  const roots = ["crates", "clients", "tests"];
  for (const dir of roots) {
    const files = walkFiles(path.join(ROOT, dir), (f) =>
      CODE_EXTS.some((ext) => f.endsWith(ext)),
    );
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

function isRustTestOnlyFile(relPath) {
  return (
    relPath.includes("/tests/") || relPath.endsWith("/tests.rs") || relPath.endsWith("_tests.rs")
  );
}

// 4. 检查 Rust 生产代码红线（含 clients/*/src-tauri/build.rs）及成员 [lints] workspace = true
function checkRustHygiene() {
  const clientBuildScripts = [];
  const clientsDir = path.join(ROOT, "clients");
  if (fs.existsSync(clientsDir)) {
    for (const entry of fs.readdirSync(clientsDir, { withFileTypes: true })) {
      if (!entry.isDirectory()) continue;
      const buildRs = path.join(clientsDir, entry.name, "src-tauri/build.rs");
      if (fs.existsSync(buildRs)) clientBuildScripts.push(buildRs);
    }
  }
  const rsFiles = [
    ...walkFiles(path.join(ROOT, "crates"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/desktop/src-tauri/src"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/mobile/src-tauri/src"), (f) => f.endsWith(".rs")),
    ...clientBuildScripts,
  ];
  for (const file of rsFiles) {
    const r = rel(file);
    if (isRustTestOnlyFile(r)) continue;
    checkRustHygieneSource(fs.readFileSync(file, "utf8"), r, fail);
  }

  for (const member of readWorkspaceMembers()) {
    const manifestRel = `${member}/Cargo.toml`;
    const full = path.join(ROOT, manifestRel);
    if (!fs.existsSync(full)) continue;
    if (!hasWorkspaceLints(fs.readFileSync(full, "utf8"))) {
      fail("rust-workspace-lints", `${manifestRel} 必须声明 [lints] workspace = true 以继承根工作区 clippy 红线`);
    }
  }
}

/** 校验 README.md / README.zh-CN.md 中的 Rust MSRV 要求与根 Cargo.toml 保持一致。 */
export function checkReadmeMsrvSync(root, failFn) {
  const rootCargo = parseToml(fs.readFileSync(path.join(root, "Cargo.toml"), "utf8"));
  const msrv = rootCargo.workspace?.package?.["rust-version"];
  if (typeof msrv !== "string" || !msrv) {
    failFn("msrv-sync", "根 Cargo.toml 缺少 [workspace.package].rust-version");
    return;
  }
  for (const docRel of ["README.md", "README.zh-CN.md"]) {
    const abs = path.join(root, docRel);
    if (!fs.existsSync(abs)) {
      failFn("msrv-sync", `缺少文档 ${docRel}`);
      continue;
    }
    const text = fs.readFileSync(abs, "utf8");
    const m = text.match(/Rust\s*(?:≥|>=)\s*(\d+\.\d+(?:\.\d+)?)/);
    if (!m) {
      failFn("msrv-sync", `${docRel} 缺少 Rust 版本要求声明（应与 Cargo.toml rust-version = "${msrv}" 一致）`);
    } else if (m[1] !== msrv) {
      failFn("msrv-sync", `${docRel} 声明 Rust ≥ ${m[1]}，与根 Cargo.toml rust-version = "${msrv}" 不一致`);
    }
  }
}

function toSnakeCase(name) {
  return name.replace(/([a-z0-9])([A-Z])/g, "$1_$2").toLowerCase();
}

function extractRustEnumVariants(src, enumName) {
  const code = stripRustTriviaAndLiterals(stripRustTestSection(src));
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
  // 仅收集顶层变体名（跳过 #[...] 属性与变体字段体，保留变体名与 `{` 间的空白）
  const variants = new Set();
  let curDepth = 0;
  let bDepth = 0;
  let p = 0;
  while (p < body.length) {
    const ch = body[p];
    if (ch === "[") {
      bDepth += 1;
      p += 1;
    } else if (ch === "]") {
      bDepth -= 1;
      p += 1;
    } else if (ch === "{" || ch === "(") {
      curDepth += 1;
      p += 1;
    } else if (ch === "}" || ch === ")") {
      curDepth -= 1;
      p += 1;
    } else if (curDepth === 0 && bDepth === 0 && /[A-Z]/.test(ch)) {
      let end = p + 1;
      while (end < body.length && /[A-Za-z0-9_]/.test(body[end])) end += 1;
      variants.add(toSnakeCase(body.slice(p, end)));
      p = end;
    } else {
      p += 1;
    }
  }
  return variants;
}

function extractTsBridgeEventKinds(ifaceTs, ts = null) {
  const { noComments } = scanTsSource(ifaceTs, "interface.ts", ts);
  const m = noComments.match(/\bexport\s+type\s+BridgeEvent\s*=/);
  if (!m) return new Set();
  let i = m.index + m[0].length;
  let depth = 0;
  while (i < noComments.length) {
    if (noComments[i] === "{") depth += 1;
    else if (noComments[i] === "}") depth -= 1;
    else if (noComments[i] === ";" && depth === 0) break;
    i += 1;
  }
  const block = noComments.slice(m.index + m[0].length, i);
  return new Set([...block.matchAll(/\bkind\s*:\s*["']([a-z0-9_]+)["']/g)].map((x) => x[1]));
}

/** 校验 Rust 与前端桥接事件通道名 `"mesh://bridge-event"` 及 BridgeEvent 联合事件集合双向一致。 */
export function checkBridgeIpcContract(root, failFn) {
  const bridgeRsPath = path.join(root, "crates/connector/src/bridge.rs");
  const updaterStatePath = path.join(root, "crates/updater/src/state.rs");
  const ifacePath = path.join(root, "clients/ui/src/bridge/interface.ts");
  const tauriPath = path.join(root, "clients/ui/src/bridge/tauri.ts");
  for (const abs of [bridgeRsPath, updaterStatePath, ifacePath, tauriPath]) {
    if (!fs.existsSync(abs)) {
      failFn("bridge-ipc-sync", `缺少桥接契约文件 ${path.relative(root, abs)}`);
      return;
    }
  }
  const bridgeRs = fs.readFileSync(bridgeRsPath, "utf8");
  const updaterRs = fs.readFileSync(updaterStatePath, "utf8");
  const ifaceTs = fs.readFileSync(ifacePath, "utf8");
  const tauriTs = fs.readFileSync(tauriPath, "utf8");

  const rustChan = bridgeRs.match(/\bpub\s+const\s+BRIDGE_EVENT_NAME\s*:\s*&str\s*=\s*"([^"]+)"/)?.[1];
  const tsChan = ifaceTs.match(/\bexport\s+const\s+BRIDGE_EVENT_CHANNEL\s*=\s*["']([^"']+)["']/)?.[1];
  if (!rustChan) {
    failFn("bridge-ipc-sync", "crates/connector/src/bridge.rs 缺少 pub const BRIDGE_EVENT_NAME");
  }
  if (!tsChan) {
    failFn("bridge-ipc-sync", "clients/ui/src/bridge/interface.ts 缺少 export const BRIDGE_EVENT_CHANNEL");
  }
  if (rustChan && tsChan && rustChan !== tsChan) {
    failFn(
      "bridge-ipc-sync",
      `桥接事件通道名漂移：Rust BRIDGE_EVENT_NAME="${rustChan}" != TS BRIDGE_EVENT_CHANNEL="${tsChan}"`,
    );
  }
  if (tsChan && !/\blisten\s*(?:<[^>]*>)?\s*\(\s*BRIDGE_EVENT_CHANNEL\b/.test(tauriTs)) {
    failFn("bridge-ipc-sync", "clients/ui/src/bridge/tauri.ts 必须通过 BRIDGE_EVENT_CHANNEL 监听桥接事件");
  }

  // 双向核对 BridgeEvent kind 集合 = BridgeEventDto ∪ UpdateBridgeEvent
  const bridgeKinds = extractRustEnumVariants(bridgeRs, "BridgeEventDto");
  const updaterKinds = extractRustEnumVariants(updaterRs, "UpdateBridgeEvent");
  const tsKinds = extractTsBridgeEventKinds(ifaceTs, loadTypeScript(root));
  if (bridgeKinds && updaterKinds && tsKinds.size > 0) {
    const rustKinds = new Set([...bridgeKinds, ...updaterKinds]);
    for (const k of rustKinds) {
      if (!tsKinds.has(k)) {
        failFn("bridge-ipc-sync", `clients/ui/src/bridge/interface.ts BridgeEvent 缺少 Rust 侧事件 kind "${k}"`);
      }
    }
    for (const k of tsKinds) {
      if (!rustKinds.has(k)) {
        failFn("bridge-ipc-sync", `clients/ui/src/bridge/interface.ts BridgeEvent 包含 Rust 侧不存在的 kind "${k}"`);
      }
    }
  } else {
    failFn(
      "bridge-ipc-sync",
      "无法完整解析 BridgeEventDto / UpdateBridgeEvent 或 TS BridgeEvent kind 集合",
    );
  }
}

// 5. 校验全仓版本号、MSRV、桥接通道与共享安全配置单一真源
function checkSingleSourceConfigs() {
  const rootCargoText = fs.readFileSync(path.join(ROOT, "Cargo.toml"), "utf8");
  const rootCargo = parseToml(rootCargoText);
  const releaseVer = rootCargo.workspace?.metadata?.meshagent?.version;
  if (typeof releaseVer !== "string" || !/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(releaseVer)) {
    fail(
      "version-sync",
      `根 Cargo.toml 缺少合法的 [workspace.metadata.meshagent].version（当前: ${releaseVer ?? "缺失"}）`,
    );
  }
  const crateVer = rootCargo.workspace?.package?.version;
  if (crateVer !== "0.1.0") {
    fail(
      "version-sync",
      `根 Cargo.toml 的 [workspace.package].version 必须固定为 "0.1.0" 以避免改发版号触发全仓重编（当前: ${crateVer ?? "缺失"}）`,
    );
  }
  const memberManifests = readWorkspaceMembers().map((m) => `${m}/Cargo.toml`);
  for (const manifest of memberManifests) {
    const parsed = parseToml(fs.readFileSync(path.join(ROOT, manifest), "utf8"));
    const pkg = parsed.package;
    if (typeof pkg?.version === "string") {
      fail("version-sync", `${manifest} 禁止重复手写硬编码 version 字段`);
    } else if (pkg?.version?.workspace !== true) {
      fail("version-sync", `${manifest} 必须使用 version.workspace = true 继承根 Cargo.toml 版本`);
    }
    if (pkg?.["rust-version"]?.workspace !== true) {
      fail("version-sync", `${manifest} 必须使用 rust-version.workspace = true 继承根 Cargo.toml MSRV`);
    }
  }
  const noDuplicateVersionFiles = [
    "clients/desktop/src-tauri/tauri.conf.json",
    "clients/mobile/src-tauri/tauri.conf.json",
    "clients/package.json",
    "clients/desktop/package.json",
    "clients/mobile/package.json",
    "clients/ui/package.json",
  ];
  for (const file of noDuplicateVersionFiles) {
    const json = JSON.parse(fs.readFileSync(path.join(ROOT, file), "utf8"));
    if (Object.prototype.hasOwnProperty.call(json, "version")) {
      fail("version-sync", `${file} 禁止重复声明 version 字段，请统一由根 Cargo.toml 继承`);
    }
  }
  // 校验双端 CSP 与更新公钥不漂移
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
  const desktopKey = desktopTauri.plugins?.updater?.pubkey;
  if (!embeddedKey || embeddedKey !== desktopKey) {
    fail("config-sync", "crates/updater EMBEDDED_PUBKEY 与桌面端 tauri.conf.json 更新公钥不一致");
  }
  checkReadmeMsrvSync(ROOT, fail);
  checkBridgeIpcContract(ROOT, fail);
}

// 6. 校验强耦合 CSS-ABI 依赖（KaTeX HTML 生成器与 CSS 样式表）版本一致，防止类名裂脑导致静默排版崩坏
function checkKatexAbiConsistency() {
  const lockPath = path.join(ROOT, "clients/package-lock.json");
  if (!fs.existsSync(lockPath)) {
    fail("katex-abi-sync", "缺少 clients/package-lock.json，无法校验 KaTeX ABI 版本一致性");
    return;
  }
  const lock = JSON.parse(fs.readFileSync(lockPath, "utf8"));
  const packages = lock.packages ?? {};
  const rootVer = packages["node_modules/katex"]?.version;
  const rehypePkg = packages["node_modules/rehype-katex"];
  const nestedVer = packages["node_modules/rehype-katex/node_modules/katex"]?.version;
  const requiredRange = rehypePkg?.dependencies?.katex;
  const majorMinor = (v) => {
    const m = typeof v === "string" ? v.match(/(\d+)\.(\d+)/) : null;
    return m ? `${m[1]}.${m[2]}` : null;
  };
  if (!rootVer) {
    fail("katex-abi-sync", "clients/package-lock.json 缺少顶层 node_modules/katex 解析记录");
    return;
  }
  if (nestedVer && majorMinor(nestedVer) !== majorMinor(rootVer)) {
    fail(
      "katex-abi-sync",
      `clients/ui 顶层 katex (${rootVer}) 与 rehype-katex 嵌套 katex (${nestedVer}) 版本不一致，会导致 KaTeX CSS 类名失配`,
    );
  }
  if (requiredRange && majorMinor(requiredRange) !== majorMinor(rootVer)) {
    fail(
      "katex-abi-sync",
      `clients/ui 顶层 katex (${rootVer}) 与 rehype-katex 依赖范围 (${requiredRange}) 主次版本不兼容，会导致 KaTeX CSS 类名失配`,
    );
  }
}

// 7. 检查测试规范：分组后的场景必须注册，E2E 和冒烟测试禁止固定 sleep 同步。
function checkTestHygiene() {
  const e2eFiles = walkFiles(path.join(ROOT, "tests/e2e"), (f) => f.endsWith(".rs"));
  const smokeFiles = walkFiles(ROOT, (f) => f.endsWith("_smoke.rs"));
  for (const file of new Set([...e2eFiles, ...smokeFiles])) {
    const lines = fs.readFileSync(file, "utf8").split("\n");
    // Cargo 只自动发现分组入口，遗漏 mod 声明会让整个文件的测试静默消失。
    if (path.basename(file) === "main.rs") {
      const dir = path.dirname(file);
      const modules = new Set(lines.map((line) => line.match(/^mod (\w+);/)?.[1]));
      for (const name of fs.readdirSync(dir)) {
        if (name.endsWith(".rs") && name !== "main.rs" && !modules.has(path.basename(name, ".rs"))) {
          fail("e2e-module", `${rel(file)} 未注册同目录的 ${name}`);
        }
      }
    }
    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i] ?? "";
      if (/\bsleep\s*\(/.test(line) && !line.includes("allow-sleep:")) {
        fail("test-no-sleep", `${rel(file)}:${i + 1} 禁止在 E2E 和冒烟测试中使用固定 sleep，请改为事件/通道等待`);
      }
    }
  }
}

const isCli = process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href;
if (isCli) {
  checkCrateDag();
  checkServerLayers();
  checkFileSizes();
  checkRustHygiene();
  checkFrontendRules(ROOT, walkFiles, rel, fail);
  checkTauriCommandContract(ROOT, fail);
  checkSingleSourceConfigs();
  checkKatexAbiConsistency();
  checkTestHygiene();

  if (errors.length > 0) {
    console.error(`\n[MeshAgent 架构守卫] 发现 ${errors.length} 项违规：\n`);
    for (const err of errors) {
      console.error(`  - ${err}`);
    }
    console.error("");
    process.exit(1);
  }

  console.log("[MeshAgent 架构守卫] 全部边界与代码规范检查通过。");
}
