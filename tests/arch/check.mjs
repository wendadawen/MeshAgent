#!/usr/bin/env node
// MeshAgent 架构边界与代码规范检查脚本

import fs from "node:fs";
import path from "node:path";
import process from "node:process";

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
      entry.name === ".git"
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

function stripRustTestSection(content) {
  const idx = content.indexOf("#[cfg(test)]");
  return idx === -1 ? content : content.slice(0, idx);
}

// 1. 检查 Rust 包级单向依赖白名单
function checkCrateDag() {
  const allowedDeps = {
    "crates/protocol/Cargo.toml": [],
    "crates/transport/Cargo.toml": ["mesh-protocol"],
    "crates/transport/wss-relay/Cargo.toml": [],
    "crates/providers/Cargo.toml": ["mesh-protocol"],
    "crates/connector/Cargo.toml": ["mesh-protocol", "mesh-transport"],
    "crates/server/Cargo.toml": ["mesh-protocol", "mesh-transport", "mesh-providers"],
    "clients/desktop/src-tauri/Cargo.toml": ["mesh-protocol", "mesh-connector", "mesh-transport"],
    "clients/mobile/src-tauri/Cargo.toml": ["mesh-protocol", "mesh-connector", "mesh-transport"],
  };

  for (const [manifestRel, allowed] of Object.entries(allowedDeps)) {
    const full = path.join(ROOT, manifestRel);
    if (!fs.existsSync(full)) continue;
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
      forbid: [/crate::workspace\b/, /crate::sessions\b/, /crate::gateway\b/, /crate::team\b/],
      desc: "storage 底座禁止依赖 workspace/sessions/gateway/team",
    },
    {
      dir: "crates/server/src/workspace",
      forbid: [/crate::storage\b/, /crate::sessions\b/, /crate::gateway\b/, /crate::team\b/],
      desc: "workspace 底座禁止依赖 storage/sessions/gateway/team",
    },
    {
      dir: "crates/server/src/sessions",
      forbid: [/crate::gateway\b/, /crate::team\b/, /\bsqlx::/],
      desc: "sessions 核心禁止反向依赖 gateway/team 或绕过 Store 直接调用 sqlx",
    },
    {
      dir: "crates/server/src/gateway",
      forbid: [/crate::team\b/, /\bsqlx::/],
      desc: "gateway 入口禁止直接依赖 team 或绕过 Store 调用 sqlx",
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
  const roots = ["crates", "clients", "tests", "scripts"];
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

// 4. 检查 Rust 生产代码禁止 unwrap / expect / panic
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
  }
}

// 4. 检查前端四层单向依赖、样式与类型红线
function checkFrontendRules() {
  const uiSrc = path.join(ROOT, "clients/ui/src");
  if (!fs.existsSync(uiSrc)) return;

  // 4.1 协议生成产物必须存在
  const genDir = path.join(uiSrc, "protocol/generated");
  for (const required of ["Command.ts", "Reply.ts", "EventEnvelope.ts", "Session.ts"]) {
    if (!fs.existsSync(path.join(genDir, required))) {
      fail("protocol-sync", `缺少自动生成的协议类型文件 clients/ui/src/protocol/generated/${required}`);
    }
  }

  // 4.2 全局 CSS 仅允许 reset.css 与 tokens.css
  const cssFiles = walkFiles(uiSrc, (f) => f.endsWith(".css"));
  for (const file of cssFiles) {
    const r = rel(file);
    const isAllowedGlobal =
      r === "clients/ui/src/styles/reset.css" || r === "clients/ui/src/styles/tokens.css";
    if (!isAllowedGlobal && !r.endsWith(".module.css")) {
      fail("css-module", `${r} 必须使用局部 .module.css，禁止新增全局样式文件`);
    }
    if (r !== "clients/ui/src/styles/tokens.css") {
      const content = fs.readFileSync(file, "utf8");
      if (/#[0-9a-fA-F]{3,8}\b/.test(content)) {
        fail("css-token", `${r} 禁止硬编码十六进制色值，请使用 tokens.css 变量`);
      }
    }
  }

  // 4.3 TS/TSX 依赖方向、类型安全与体量上限
  const tsFiles = walkFiles(uiSrc, (f) => f.endsWith(".ts") || f.endsWith(".tsx"));
  for (const file of tsFiles) {
    const r = rel(file);
    if (r.startsWith("clients/ui/src/protocol/generated/")) continue;

    const content = fs.readFileSync(file, "utf8");
    if (/\bany\b/.test(content.replace(/\/\/.*$/gm, ""))) {
      const hasTypeAny = /:\s*any\b|\bas\s+any\b|<any>/.test(content);
      if (hasTypeAny) {
        fail("ts-no-any", `${r} 禁止使用 any 类型`);
      }
    }
    if (/@ts-ignore|@ts-expect-error/.test(content)) {
      fail("ts-no-ignore", `${r} 禁止使用 @ts-ignore / @ts-expect-error`);
    }
    if (r.endsWith(".tsx") && /\bstyle=\{\{/.test(content)) {
      fail("ui-no-inline-style", `${r} 禁止内联 style={{...}}，请使用 CSS Modules`);
    }
    if (r.endsWith(".tsx") && /#[0-9a-fA-F]{3,8}\b/.test(content)) {
      fail("ui-no-hard-color", `${r} 禁止在组件中硬编码色值`);
    }

    // 层级依赖检查
    if (r.startsWith("clients/ui/src/components/")) {
      if (/from\s+["'][^"']*\/(state|bridge)\b/.test(content)) {
        fail("ui-layer", `${r} 纯展示组件禁止引用 state/ 或 bridge/`);
      }
    }
    if (r.startsWith("clients/ui/src/state/")) {
      if (/from\s+["'][^"']*\/(components|views)\b/.test(content)) {
        fail("ui-layer", `${r} 状态层禁止反向引用 components/ 或 views/`);
      }
    }
    if (r.startsWith("clients/ui/src/state/") || r.startsWith("clients/ui/src/views/")) {
      if (/from\s+["']@tauri-apps\//.test(content) || /\bnew\s+WebSocket\s*\(/.test(content)) {
        fail("ui-layer", `${r} 禁止直接调用 Tauri API 或原生 WebSocket，必须经由 bridge/interface.ts`);
      }
    }
  }
}

// 5. 检查测试规范（E2E 禁止固定 sleep 同步）
function checkTestHygiene() {
  const e2eFiles = walkFiles(path.join(ROOT, "tests/e2e"), (f) => f.endsWith(".rs"));
  for (const file of e2eFiles) {
    const lines = fs.readFileSync(file, "utf8").split("\n");
    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i] ?? "";
      if (/\bsleep\s*\(/.test(line) && !line.includes("allow-sleep:")) {
        fail("test-no-sleep", `${rel(file)}:${i + 1} 禁止在 E2E 中使用固定 sleep，请改为事件/通道等待`);
      }
    }
  }
}

checkCrateDag();
checkServerLayers();
checkFileSizes();
checkRustHygiene();
checkFrontendRules();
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
