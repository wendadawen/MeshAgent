#!/usr/bin/env node
// MeshAgent 架构边界与代码规范检查脚本

import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { pathToFileURL } from "node:url";
import { checkFrontendRules, checkTauriCommandContract } from "./frontend.mjs";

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

/** 跳过 Rust 注释、字符串、原始字符串与字符字面量，返回跳过后的下标（未命中返回 -1）。 */
function skipRustTriviaOrLiteral(src, i) {
  const ch = src[i];
  const next = src[i + 1];
  if (ch === "/" && next === "/") {
    const nl = src.indexOf("\n", i + 2);
    return nl === -1 ? src.length : nl + 1;
  }
  if (ch === "/" && next === "*") {
    let depth = 1;
    let p = i + 2;
    while (p < src.length && depth > 0) {
      if (src[p] === "/" && src[p + 1] === "*") {
        depth += 1;
        p += 2;
      } else if (src[p] === "*" && src[p + 1] === "/") {
        depth -= 1;
        p += 2;
      } else {
        p += 1;
      }
    }
    return p;
  }
  // 原始字符串：r"...", r#"..."#, br#"..."#, cr#"..."#
  let rawStart = -1;
  if (ch === "r") rawStart = i + 1;
  else if ((ch === "b" || ch === "c") && next === "r") rawStart = i + 2;
  if (rawStart !== -1 && (src[rawStart] === '"' || src[rawStart] === "#")) {
    let p = rawStart;
    while (src[p] === "#") p += 1;
    if (src[p] === '"') {
      const hashes = p - rawStart;
      const closeToken = `"${"#".repeat(hashes)}`;
      const end = src.indexOf(closeToken, p + 1);
      return end === -1 ? src.length : end + closeToken.length;
    }
  }
  // 普通/字节/C 字符串："...", b"...", c"..."
  let strStart = -1;
  if (ch === '"') strStart = i;
  else if ((ch === "b" || ch === "c") && next === '"') strStart = i + 1;
  if (strStart !== -1) {
    let p = strStart + 1;
    while (p < src.length) {
      if (src[p] === "\\") {
        p += 2;
      } else if (src[p] === '"') {
        return p + 1;
      } else {
        p += 1;
      }
    }
    return src.length;
  }
  // 字符/字节字面量：'a', '\n', b'x'（不误吞生命周期 'a）
  let charStart = -1;
  if (ch === "'") charStart = i;
  else if (ch === "b" && next === "'") charStart = i + 1;
  if (charStart !== -1) {
    if (src[charStart + 1] === "\\") {
      let p = charStart + 2;
      while (p < src.length && src[p] !== "'" && src[p] !== "\n") {
        p += src[p] === "\\" ? 2 : 1;
      }
      if (src[p] === "'") return p + 1;
    } else if (src[charStart + 1] && src[charStart + 1] !== "\n" && src[charStart + 2] === "'") {
      return charStart + 3;
    }
  }
  return -1;
}

function skipWsAndComments(src, i) {
  let p = i;
  while (p < src.length) {
    if (/\s/.test(src[p])) {
      p += 1;
      continue;
    }
    if ((src[p] === "/" && src[p + 1] === "/") || (src[p] === "/" && src[p + 1] === "*")) {
      p = skipRustTriviaOrLiteral(src, p);
      continue;
    }
    break;
  }
  return p;
}

/**
 * 精准剥离 Rust 文件中的 `#[cfg(test)] mod xxx;` 与 `#[cfg(test)] mod xxx { ... }`，
 * 保留其后的全部生产代码（绝不截断，也不误吞顶层 `#[cfg(test)] use ...;`）。
 */
export function stripRustTestSection(content) {
  let out = "";
  let i = 0;
  while (i < content.length) {
    const skipped = skipRustTriviaOrLiteral(content, i);
    if (skipped !== -1) {
      out += content.slice(i, skipped);
      i = skipped;
      continue;
    }
    if (content[i] === "#" && content[i + 1] === "[") {
      const cfgMatch = content.slice(i).match(/^#\[\s*cfg\s*\(\s*test\s*\)\s*\]/);
      if (cfgMatch) {
        let p = skipWsAndComments(content, i + cfgMatch[0].length);
        // 跳过夹在 #[cfg(test)] 与 mod 之间的其他外部属性（如 #[allow(...)]、#[path = "..."]）
        while (content[p] === "#" && content[p + 1] === "[") {
          let bDepth = 1;
          p += 2;
          while (p < content.length && bDepth > 0) {
            const lit = skipRustTriviaOrLiteral(content, p);
            if (lit !== -1) {
              p = lit;
              continue;
            }
            if (content[p] === "[") bDepth += 1;
            else if (content[p] === "]") bDepth -= 1;
            p += 1;
          }
          p = skipWsAndComments(content, p);
        }
        const modMatch = content
          .slice(p)
          .match(/^(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+[A-Za-z_][A-Za-z0-9_]*\b/);
        if (modMatch) {
          p = skipWsAndComments(content, p + modMatch[0].length);
          if (content[p] === ";") {
            const end = p + 1;
            out += content.slice(i, end).replace(/[^\n]/g, "");
            i = end;
            continue;
          }
          if (content[p] === "{") {
            let depth = 1;
            p += 1;
            while (p < content.length && depth > 0) {
              const lit = skipRustTriviaOrLiteral(content, p);
              if (lit !== -1) {
                p = lit;
                continue;
              }
              if (content[p] === "{") depth += 1;
              else if (content[p] === "}") depth -= 1;
              p += 1;
            }
            out += content.slice(i, p).replace(/[^\n]/g, "");
            i = p;
            continue;
          }
        }
      }
    }
    out += content[i];
    i += 1;
  }
  return out;
}

function readWorkspaceMembers() {
  const rootCargo = fs.readFileSync(path.join(ROOT, "Cargo.toml"), "utf8");
  const wsSection = rootCargo.match(/^\[workspace\][\s\S]*?(?=^\[|(?![\s\S]))/m)?.[0] ?? "";
  const membersMatch = wsSection.match(/\bmembers\s*=\s*\[([\s\S]*?)\]/);
  if (!membersMatch) return [];
  const noComments = membersMatch[1].replace(/#.*$/gm, "");
  return [...noComments.matchAll(/"([^"]+)"/g)].map((m) => m[1]);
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
    const text = fs.readFileSync(full, "utf8");
    const matches = [...text.matchAll(/^\s*(mesh-[a-z0-9_-]+)\s*=/gm)].map((m) => m[1]);
    for (const dep of matches) {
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
      forbid: [
        /(?:crate|super)::workspace\b/,
        /(?:crate|super)::sessions\b/,
        /(?:crate|super)::gateway\b/,
        /(?:crate|super)::team\b/,
      ],
      desc: "storage 底座禁止依赖 workspace/sessions/gateway/team",
    },
    {
      dir: "crates/server/src/workspace",
      forbid: [
        /(?:crate|super)::storage\b/,
        /(?:crate|super)::sessions\b/,
        /(?:crate|super)::gateway\b/,
        /(?:crate|super)::team\b/,
      ],
      desc: "workspace 底座禁止依赖 storage/sessions/gateway/team",
    },
    {
      dir: "crates/server/src/sessions",
      forbid: [/(?:crate|super)::gateway\b/, /(?:crate|super)::team\b/, /\bsqlx::/],
      desc: "sessions 核心禁止反向依赖 gateway/team 或绕过 Store 直接调用 sqlx",
    },
    {
      dir: "crates/server/src/gateway",
      forbid: [/(?:crate|super)::team\b/, /\bsqlx::/],
      desc: "gateway 入口禁止直接依赖 team 或绕过 Store 调用 sqlx",
    },
    {
      dir: "crates/server/src/team",
      forbid: [/(?:crate|super)::gateway\b/, /\bsqlx::/],
      desc: "team 编排层禁止反向依赖 gateway 或绕过 Store 调用 sqlx",
    },
  ];

  for (const rule of rules) {
    const files = walkFiles(path.join(ROOT, rule.dir), (f) => f.endsWith(".rs"));
    for (const file of files) {
      const prod = stripRustTestSection(fs.readFileSync(file, "utf8"));
      for (const pattern of rule.forbid) {
        if (pattern.test(prod)) {
          fail("server-layer", `${rel(file)} 违反规则：${rule.desc}（命中 ${pattern}）`);
        }
      }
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

// 4. 检查 Rust 生产代码禁止 unwrap / expect / panic / todo / unimplemented / dbg / unsafe
function checkRustHygiene() {
  const rsFiles = [
    ...walkFiles(path.join(ROOT, "crates"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/desktop/src-tauri/src"), (f) => f.endsWith(".rs")),
    ...walkFiles(path.join(ROOT, "clients/mobile/src-tauri/src"), (f) => f.endsWith(".rs")),
  ];
  for (const file of rsFiles) {
    const r = rel(file);
    if (isRustTestOnlyFile(r)) continue;
    const raw = fs.readFileSync(file, "utf8");
    const prod = stripRustTestSection(raw);
    const strippedComments = prod
      .replace(/\/\*[\s\S]*?\*\//g, "")
      .split("\n")
      .filter((line) => !line.trimStart().startsWith("//"))
      .join("\n");
    if (/\.unwrap\s*\(/.test(strippedComments)) {
      fail("rust-no-unwrap", `${r} 生产代码禁止使用 .unwrap()`);
    }
    if (/\.expect\s*\(/.test(strippedComments)) {
      fail("rust-no-expect", `${r} 生产代码禁止使用 .expect()`);
    }
    if (/\bpanic!\s*\(/.test(strippedComments)) {
      fail("rust-no-panic", `${r} 生产代码禁止使用 panic!()`);
    }
    if (/\b(?:todo!|unimplemented!|dbg!)\s*\(/.test(strippedComments)) {
      fail("rust-no-todo", `${r} 生产代码禁止使用 todo!()/unimplemented!()/dbg!()`);
    }
    if (/\bunsafe\s*(?:\{|fn\b|impl\b|trait\b)/.test(strippedComments)) {
      fail("rust-no-unsafe", `${r} 生产代码禁止使用 unsafe`);
    }
    if (/#\[\s*allow\([^)]*too_many_arguments[^)]*\)\s*\]/.test(strippedComments)) {
      fail("rust-no-too-many-args", `${r} 生产代码禁止使用 #[allow(clippy::too_many_arguments)]，请收敛为参数结构体`);
    }
  }
}

// 5. 校验全仓版本号与共享安全配置单一真源（唯一发版版本号位于根 Cargo.toml 的 [workspace.metadata.meshagent]）
function checkSingleSourceConfigs() {
  const rootCargo = fs.readFileSync(path.join(ROOT, "Cargo.toml"), "utf8");
  const sectionMatch = (name) => {
    const escaped = name.replaceAll(".", "\\.");
    const m = rootCargo.match(new RegExp(`^\\[${escaped}\\][\\s\\S]*?(?=^\\[|(?![\\s\\S]))`, "m"));
    return m?.[0] ?? "";
  };
  const releaseVer = sectionMatch("workspace.metadata.meshagent").match(
    /^\s*version\s*=\s*"([^"]+)"/m,
  )?.[1];
  if (!releaseVer || !/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(releaseVer)) {
    fail(
      "version-sync",
      `根 Cargo.toml 缺少合法的 [workspace.metadata.meshagent].version（当前: ${releaseVer ?? "缺失"}）`,
    );
  }
  const crateVer = sectionMatch("workspace.package").match(/^\s*version\s*=\s*"([^"]+)"/m)?.[1];
  if (crateVer !== "0.1.0") {
    fail(
      "version-sync",
      `根 Cargo.toml 的 [workspace.package].version 必须固定为 "0.1.0" 以避免改发版号触发全仓重编（当前: ${crateVer ?? "缺失"}）`,
    );
  }
  const memberManifests = readWorkspaceMembers().map((m) => `${m}/Cargo.toml`);
  for (const manifest of memberManifests) {
    const text = fs.readFileSync(path.join(ROOT, manifest), "utf8");
    if (!/^\s*version\.workspace\s*=\s*true\b/m.test(text)) {
      fail("version-sync", `${manifest} 必须使用 version.workspace = true 继承根 Cargo.toml 版本`);
    }
    if (/^\s*version\s*=\s*"/m.test(text)) {
      fail("version-sync", `${manifest} 禁止重复手写硬编码 version 字段`);
    }
    if (!/^\s*rust-version\.workspace\s*=\s*true\b/m.test(text)) {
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
  checkFrontendRules(ROOT, walkFiles, rel, fail, stripRustTestSection);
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
