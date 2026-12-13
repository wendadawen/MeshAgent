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

function stripRustTestSection(content) {
  // 仅剥离文件尾部的 `#[cfg(test)] mod ...` 块，避免文件中部单个测试辅助方法导致后续生产代码逃逸守卫。
  const m = content.match(
    /^[ \t]*#\[cfg\(test\)\][ \t]*\n(?:[ \t]*#\[[^\]]+\][ \t]*\n)*[ \t]*(?:pub(?:\([^)]*\))?\s+)?mod\b/m,
  );
  return m?.index === undefined ? content : content.slice(0, m.index);
}

// 1. 检查 Rust 包级单向依赖白名单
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

  // 4.1 协议生成产物必须存在，且严禁已删旧等级、编组或工作树协议类型与命令回流
  const genDir = path.join(uiSrc, "protocol/generated");
  for (const required of [
    "Command.ts",
    "Reply.ts",
    "EventEnvelope.ts",
    "Session.ts",
    "CollabChild.ts",
    "CollabTurn.ts",
    "ExternalMcpServer.ts",
  ]) {
    if (!fs.existsSync(path.join(genDir, required))) {
      fail("protocol-sync", `缺少自动生成的协议类型文件 clients/ui/src/protocol/generated/${required}`);
    }
  }
  for (const retired of [
    "SessionRoster.ts",
    "RosterRow.ts",
    "LinkLevel.ts",
    "WebDownloadInfo.ts",
    "WebDownloadStatus.ts",
  ]) {
    if (fs.existsSync(path.join(genDir, retired))) {
      fail("protocol-retired", `已删除协议类型不应回流: clients/ui/src/protocol/generated/${retired}`);
    }
  }
  const protocolChecks = [
    ["clients/ui/src/protocol/generated/LinkInfo.ts", /\blevel\s*:/],
    [
      "clients/ui/src/protocol/index.ts",
      /\b(SessionRoster|RosterRow|LinkLevel|WebDownloadInfo|WebDownloadStatus)\b/,
    ],
    [
      "clients/ui/src/protocol/generated/Session.ts",
      /\b(SessionRoster|RosterRow|roster|roster_row_id|worktree_branch|worktree_base_branch)\b/,
    ],
    [
      "clients/ui/src/protocol/generated/Command.ts",
      /\b(SessionRoster|RosterRow|LinkLevel|update_link_level|set_session_roster|grant_history|detach_session|web_download_list|web_download_read|web_download_remove|search_content)\b|"type":\s*"create_session"[^}]*\broster\b/,
    ],
    ["clients/ui/src/protocol/generated/CollabChild.ts", /\bdetached\s*\??:/],
    [
      "clients/ui/src/protocol/generated/Event.ts",
      /\b(history_source_id|web_download_requested)\b/,
    ],
    ["clients/ui/src/protocol/generated/ApprovalRequest.ts", /\bhistory\s*\??:/],
  ];
  for (const [r, pattern] of protocolChecks) {
    const abs = path.join(ROOT, r);
    if (fs.existsSync(abs) && pattern.test(fs.readFileSync(abs, "utf8"))) {
      fail("protocol-retired", `${r} 不允许包含已删除的协议类型、字段或命令`);
    }
  }
  for (const file of walkFiles(path.join(ROOT, "crates/protocol/src"), (f) => f.endsWith(".rs"))) {
    const prod = fs.readFileSync(file, "utf8").split("#[cfg(test)]")[0] ?? "";
    if (
      /\b(SessionRoster|RosterRow|LinkLevel|UpdateLinkLevel|SetSessionRoster|DEFAULT_SILENT_WAKE_MINUTES|roster_row_id|worktree_branch|worktree_base_branch|GrantHistory|DetachSession|history_source_id|WebDownloadInfo|WebDownloadStatus|WebDownloadList|WebDownloadRead|WebDownloadRemove|WebDownloadRequested|search_content)\b|\b(?:roster|detached)\s*:/.test(
        prod,
      )
    ) {
      fail("protocol-retired", `${rel(file)} 协议定义不允许回流已删除的类型、字段或命令`);
    }
  }

  // 4.2 全局 CSS 仅允许 reset.css 与 tokens.css，且所有 :hover / ::-webkit-scrollbar 必须限定在精细指针媒体查询内
  const cssFiles = walkFiles(uiSrc, (f) => f.endsWith(".css"));
  for (const file of cssFiles) {
    const r = rel(file);
    const isAllowedGlobal =
      r === "clients/ui/src/styles/reset.css" || r === "clients/ui/src/styles/tokens.css";
    if (!isAllowedGlobal && !r.endsWith(".module.css")) {
      fail("css-module", `${r} 必须使用局部 .module.css，禁止新增全局样式文件`);
    }
    const content = fs.readFileSync(file, "utf8");
    if (r !== "clients/ui/src/styles/tokens.css" && /#[0-9a-fA-F]{3,8}\b/.test(content)) {
      fail("css-token", `${r} 禁止硬编码十六进制色值，请使用 tokens.css 变量`);
    }
    checkCssTouchSafety(content, r);
  }

  // 4.3 TS/TSX 依赖方向、类型安全与体量上限
  const tsFiles = walkFiles(uiSrc, (f) => f.endsWith(".ts") || f.endsWith(".tsx"));
  for (const file of tsFiles) {
    const r = rel(file);
    if (r.startsWith("clients/ui/src/protocol/generated/")) continue;

    const content = fs.readFileSync(file, "utf8");
    const noComments = content.replace(/\/\/.*$/gm, "").replace(/\/\*[\s\S]*?\*\//g, "");
    if (/\bany\b/.test(noComments)) {
      const hasTypeAny =
        /:\s*any\b|\bas\s+any\b|<[^>]*\bany\b[^>]*>|=>\s*any\b|type\s+\w+\s*=\s*any\b/.test(
          noComments,
        );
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
      if (/from\s+["'][^"']*\/(state|bridge|views)\b/.test(content)) {
        fail("ui-layer", `${r} 纯展示组件禁止引用 state/、bridge/ 或 views/`);
      }
    }
    if (r.startsWith("clients/ui/src/state/")) {
      if (/from\s+["'][^"']*\/(components|views)\b/.test(content)) {
        fail("ui-layer", `${r} 状态层禁止反向引用 components/ 或 views/`);
      }
    }
    if (
      r.startsWith("clients/ui/src/components/") ||
      r.startsWith("clients/ui/src/state/") ||
      r.startsWith("clients/ui/src/views/")
    ) {
      if (/from\s+["']@tauri-apps\//.test(content) || /\bnew\s+WebSocket\s*\(/.test(content)) {
        fail("ui-layer", `${r} 禁止直接调用 Tauri API 或原生 WebSocket，必须经由 bridge/interface.ts`);
      }
    }

    // 4.4 禁止在 bridge/ 之外触碰原生全局钩子与宿主私有事件
    if (!r.startsWith("clients/ui/src/bridge/")) {
      if (/\b__mesh[A-Za-z0-9_]*\b|["']mesh-host-resume["']/.test(content)) {
        fail("ui-no-native-global", `${r} 禁止绕过 bridge/interface.ts 直接访问原生全局钩子或宿主事件`);
      }
    }

    // 4.5 校验 CSS Modules 引用的类名全部真实存在（杜绝 undefined 类名导致排版错乱）
    checkCssModuleKeys(file, content, r);

    // 4.6 校验 Zustand selector 不构造新数组/新对象引用（杜绝 React 19 无限重渲染白屏）
    checkZustandSelectors(content, r);
  }
}

/** 校验 CSS 中所有 :hover 与 ::-webkit-scrollbar 均处于 @media (hover: hover) 块内，避免触屏粘滞高亮与占位滚动槽。 */
function checkCssTouchSafety(content, relPath) {
  let i = 0;
  const n = content.length;
  while (i < n) {
    if (/\s/.test(content[i])) {
      i += 1;
      continue;
    }
    if (content[i] === "/" && content[i + 1] === "*") {
      const end = content.indexOf("*/", i + 2);
      i = end === -1 ? n : end + 2;
      continue;
    }
    const start = i;
    let brace = -1;
    while (i < n) {
      if (content[i] === "/" && content[i + 1] === "*") {
        const end = content.indexOf("*/", i + 2);
        i = end === -1 ? n : end + 2;
        continue;
      }
      if (content[i] === "{") {
        brace = i;
        break;
      }
      if (content[i] === ";") {
        i += 1;
        break;
      }
      i += 1;
    }
    if (brace === -1) continue;
    let depth = 1;
    i = brace + 1;
    while (i < n && depth > 0) {
      if (content[i] === "{") depth += 1;
      else if (content[i] === "}") depth -= 1;
      i += 1;
    }
    const header = content.slice(start, brace).trim();
    const block = content.slice(brace, i);
    if (header.startsWith("@media") && /\bhover\s*:\s*hover\b/.test(header)) {
      continue;
    }
    if (header.startsWith("@media") && (/:hover\b|::-webkit-scrollbar/.test(block))) {
      fail(
        "css-touch-safe",
        `${relPath} 的非 hover 媒体查询块内包含 :hover 或 ::-webkit-scrollbar，请放进 @media (hover: hover)`,
      );
      continue;
    }
    if (/:hover\b/.test(header)) {
      fail("css-touch-safe", `${relPath} 存在裸 :hover 规则「${header.slice(0, 60)}」，请放进 @media (hover: hover)`);
    }
    if (/::-webkit-scrollbar/.test(header)) {
      fail("css-touch-safe", `${relPath} 存在全局 ::-webkit-scrollbar，请放进 @media (hover: hover)`);
    }
  }
}

/** 静态核对每个 `import styles from "./X.module.css"` 引用的类名是否都在 CSS 中定义（兼容点号与括号下标）。 */
function checkCssModuleKeys(filePath, content, relPath) {
  const imports = [...content.matchAll(/import\s+(\w+)\s+from\s+["']([^"']+\.module\.css)["']/g)];
  for (const [, ident, cssSpec] of imports) {
    const cssPath = path.resolve(path.dirname(filePath), cssSpec);
    if (!fs.existsSync(cssPath)) {
      fail("css-module-key", `${relPath} 引用的样式文件不存在: ${cssSpec}`);
      continue;
    }
    const cssText = fs.readFileSync(cssPath, "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
    const defined = new Set([...cssText.matchAll(/\.([A-Za-z_][A-Za-z0-9_-]*)/g)].map((m) => m[1]));
    const dotRefs = [...content.matchAll(new RegExp(`\\b${ident}\\.([A-Za-z_][A-Za-z0-9_]*)`, "g"))];
    const bracketRefs = [
      ...content.matchAll(new RegExp(`\\b${ident}\\[["']([A-Za-z_][A-Za-z0-9_-]*)["']\\]`, "g")),
    ];
    for (const [, key] of [...dotRefs, ...bracketRefs]) {
      if (!defined.has(key)) {
        fail("css-module-key", `${relPath} 引用了未定义的样式类 ${ident}.${key}（${cssSpec} 中不存在 .${key}）`);
      }
    }
  }
}

/** 平衡括号提取完整 Zustand selector 表达式，拦截返回新数组/新对象引用的写法，防止 React 19 无限重渲染。 */
function checkZustandSelectors(content, relPath) {
  const callRe = /\b(?:useMesh|usePrefs|useUpdater)\s*\(/g;
  let match;
  while ((match = callRe.exec(content)) !== null) {
    let i = match.index + match[0].length;
    let depth = 1;
    while (i < content.length && depth > 0) {
      const ch = content[i];
      if (ch === "(") depth += 1;
      else if (ch === ")") depth -= 1;
      i += 1;
    }
    if (depth !== 0) continue;
    const arg = content.slice(match.index + match[0].length, i - 1).trim();
    const arrowIdx = arg.indexOf("=>");
    if (arrowIdx === -1) continue;
    const body = arg.slice(arrowIdx + 2).trim();
    const lineNo = content.slice(0, match.index).split("\n").length;
    if (/^\(\s*\{|^\[|\?\?\s*(?:\[\s*\]|\{\s*\})/.test(body)) {
      fail(
        "zustand-stable-selector",
        `${relPath}:${lineNo} Zustand selector 禁止直接构造新对象或空数组字面量，请改用 useMemo 或静态常量`,
      );
      continue;
    }
    const stripped = body.replace(/\.(?:length|some|every|find|findIndex|includes)\b[\s\S]*$/, "");
    if (/\.(?:filter|map|slice|concat)\s*\(|\bObject\.(?:keys|values|entries)\s*\(/.test(stripped)) {
      if (!/\.(?:length|some|every|find|findIndex|includes)\b/.test(body)) {
        fail(
          "zustand-stable-selector",
          `${relPath}:${lineNo} Zustand selector 禁止直接返回 .filter()/.map()/.slice()/Object.* 新数组，请改用 useMemo 派生`,
        );
      }
    }
  }
}

// 5. 校验全仓各包与原生壳版本号严格一致，防止发布版本漂移引发“本机 Hub 无限重启换新”循环
function checkVersionConsistency() {
  const readTomlVer = (p) =>
    fs.readFileSync(path.join(ROOT, p), "utf8").match(/^\s*version\s*=\s*"([^"]+)"/m)?.[1];
  const readJsonVer = (p) => JSON.parse(fs.readFileSync(path.join(ROOT, p), "utf8")).version;
  const targets = [
    ["Cargo.toml", readTomlVer("Cargo.toml")],
    ["clients/desktop/src-tauri/Cargo.toml", readTomlVer("clients/desktop/src-tauri/Cargo.toml")],
    ["clients/desktop/src-tauri/tauri.conf.json", readJsonVer("clients/desktop/src-tauri/tauri.conf.json")],
    ["clients/desktop/package.json", readJsonVer("clients/desktop/package.json")],
    ["clients/mobile/src-tauri/Cargo.toml", readTomlVer("clients/mobile/src-tauri/Cargo.toml")],
    ["clients/mobile/src-tauri/tauri.conf.json", readJsonVer("clients/mobile/src-tauri/tauri.conf.json")],
    ["clients/mobile/package.json", readJsonVer("clients/mobile/package.json")],
    ["clients/ui/package.json", readJsonVer("clients/ui/package.json")],
  ];
  const base = targets[0][1];
  for (const [file, ver] of targets) {
    if (!ver || ver !== base) {
      fail("version-sync", `${file} 版本号为 ${ver ?? "缺失"}，与根 Cargo.toml (${base}) 不一致`);
    }
  }
}

// 6. 校验强耦合 CSS-ABI 依赖（KaTeX HTML 生成器与 CSS 样式表）版本一致，防止类名裂脑导致静默排版崩坏
function checkKatexAbiConsistency() {
  const lockPath = path.join(ROOT, "clients/ui/package-lock.json");
  if (!fs.existsSync(lockPath)) {
    fail("katex-abi-sync", "缺少 clients/ui/package-lock.json，无法校验 KaTeX ABI 版本一致性");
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
    fail("katex-abi-sync", "clients/ui/package-lock.json 缺少顶层 node_modules/katex 解析记录");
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

// 7. 检查测试规范：分组后的场景必须注册，E2E 禁止固定 sleep 同步。
function checkTestHygiene() {
  const e2eFiles = walkFiles(path.join(ROOT, "tests/e2e"), (f) => f.endsWith(".rs"));
  for (const file of e2eFiles) {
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
checkVersionConsistency();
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
