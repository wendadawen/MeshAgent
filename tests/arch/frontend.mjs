// 前端四层边界、协议产物、CSS Modules、Zustand 与 Tauri IPC 契约守卫。

import fs from "node:fs";
import path from "node:path";
import { checkLayerImport, checkStateAcyclic, createImportReader } from "./uiImports.mjs";

/** 剥离 :global(...) 包装与 CSS 注释，避免把外部库全局类（如 .hljs-* / .katex-*）误判为未用本地类。 */
function stripCssGlobalBlocks(css) {
  let out = "";
  let i = 0;
  while (i < css.length) {
    if (css.startsWith(":global(", i)) {
      let depth = 1;
      i += 8;
      while (i < css.length && depth > 0) {
        if (css[i] === "(") depth += 1;
        else if (css[i] === ")") depth -= 1;
        i += 1;
      }
      continue;
    }
    out += css[i];
    i += 1;
  }
  return out;
}

/** 仅扫描 CSS 规则选择器头部（跳过声明体与 @keyframes 块），提取本地 .className 定义集合。 */
function extractLocalCssClasses(rawCss) {
  const css = stripCssGlobalBlocks(rawCss.replace(/\/\*[\s\S]*?\*\//g, ""));
  const defined = new Set();
  const scanBlock = (text) => {
    let i = 0;
    const n = text.length;
    while (i < n) {
      while (i < n && /\s/.test(text[i])) i += 1;
      const start = i;
      let brace = -1;
      while (i < n) {
        if (text[i] === "{") {
          brace = i;
          break;
        }
        if (text[i] === ";") {
          i += 1;
          break;
        }
        i += 1;
      }
      if (brace === -1) continue;
      let depth = 1;
      i = brace + 1;
      while (i < n && depth > 0) {
        if (text[i] === "{") depth += 1;
        else if (text[i] === "}") depth -= 1;
        i += 1;
      }
      const header = text.slice(start, brace).trim();
      const body = text.slice(brace + 1, i - 1);
      if (header.startsWith("@keyframes") || header.startsWith("@-webkit-keyframes")) continue;
      if (header.startsWith("@media") || header.startsWith("@supports") || header.startsWith("@layer")) {
        scanBlock(body);
        continue;
      }
      if (header.startsWith("@")) continue;
      for (const m of header.matchAll(/\.([A-Za-z_][A-Za-z0-9_-]*)/g)) {
        defined.add(m[1]);
      }
    }
  };
  scanBlock(css);
  return defined;
}

/** 校验 CSS 中所有 :hover 与 ::-webkit-scrollbar 均处于 @media (hover: hover) 块内，避免触屏粘滞高亮与占位滚动槽。 */
function checkCssTouchSafety(content, relPath, fail) {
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
    if (header.startsWith("@media") && /\bhover\s*:\s*hover\b/.test(header)) continue;
    if (header.startsWith("@media") && /:hover\b|::-webkit-scrollbar/.test(block)) {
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

/** 平衡括号提取完整 Zustand selector 表达式，拦截返回新数组/新对象引用的写法，防止 React 19 无限重渲染。 */
function checkZustandSelectors(content, relPath, fail) {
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

/** 校验 TypeScript 类型纪律（禁止 any 与 @ts-ignore / @ts-expect-error），覆盖 src 与 tests。 */
function checkTsDiscipline(content, relPath, fail) {
  const noComments = content.replace(/\/\/.*$/gm, "").replace(/\/\*[\s\S]*?\*\//g, "");
  if (/\bany\b/.test(noComments)) {
    const hasTypeAny =
      /:\s*any\b|\bas\s+any\b|<[^>]*\bany\b[^>]*>|=>\s*any\b|type\s+\w+\s*=\s*any\b/.test(
        noComments,
      );
    if (hasTypeAny) fail("ts-no-any", `${relPath} 禁止使用 any 类型`);
  }
  if (/@ts-ignore|@ts-expect-error/.test(content)) {
    fail("ts-no-ignore", `${relPath} 禁止使用 @ts-ignore / @ts-expect-error`);
  }
}

/** 校验协议生成产物完整、无孤立幽灵文件，且严禁已退役协议类型/字段/命令回流。 */
function checkProtocolSync(root, uiSrc, walkFiles, rel, fail, stripRustTestSection) {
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
    "QuotaSource.ts",
  ]) {
    if (fs.existsSync(path.join(genDir, retired))) {
      fail("protocol-retired", `已删除协议类型不应回流: clients/ui/src/protocol/generated/${retired}`);
    }
  }

  // 反向核对 generated/*.ts 是否全部可由 protocol/index.ts 可达，阻断删除 Rust 类型后的幽灵产物残留。
  const indexPath = path.join(uiSrc, "protocol/index.ts");
  if (fs.existsSync(genDir) && fs.existsSync(indexPath)) {
    const indexText = fs.readFileSync(indexPath, "utf8");
    const genFiles = fs.readdirSync(genDir).filter((f) => f.endsWith(".ts"));
    const genSet = new Set(genFiles);
    const reachable = new Set();
    const queue = [];
    for (const [, name] of indexText.matchAll(/from\s+["']\.\/generated\/([^"']+)["']/g)) {
      const file = name.endsWith(".ts") ? name : `${name}.ts`;
      if (!genSet.has(file)) {
        fail("protocol-sync", `clients/ui/src/protocol/index.ts 引用了不存在的生成文件 ${file}`);
      } else if (!reachable.has(file)) {
        reachable.add(file);
        queue.push(file);
      }
    }
    while (queue.length > 0) {
      const cur = queue.pop();
      const text = fs.readFileSync(path.join(genDir, cur), "utf8");
      for (const [, dep] of text.matchAll(/from\s+["']\.\/([^"']+)["']/g)) {
        const file = dep.endsWith(".ts") ? dep : `${dep}.ts`;
        if (genSet.has(file) && !reachable.has(file)) {
          reachable.add(file);
          queue.push(file);
        }
      }
    }
    for (const file of genFiles) {
      if (!reachable.has(file)) {
        fail("protocol-ghost", `clients/ui/src/protocol/generated/${file} 未被 protocol/index.ts 导出或引用，疑为幽灵产物`);
      }
    }
  }

  const protocolChecks = [
    ["clients/ui/src/protocol/generated/LinkInfo.ts", /\blevel\s*:/],
    [
      "clients/ui/src/protocol/index.ts",
      /\b(SessionRoster|RosterRow|LinkLevel|WebDownloadInfo|WebDownloadStatus|QuotaSource)\b/,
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
    ["clients/ui/src/protocol/generated/Event.ts", /\b(history_source_id|web_download_requested)\b/],
    ["clients/ui/src/protocol/generated/ApprovalRequest.ts", /\bhistory\s*\??:/],
  ];
  for (const [r, pattern] of protocolChecks) {
    const abs = path.join(root, r);
    if (fs.existsSync(abs) && pattern.test(fs.readFileSync(abs, "utf8"))) {
      fail("protocol-retired", `${r} 不允许包含已删除的协议类型、字段或命令`);
    }
  }
  for (const file of walkFiles(path.join(root, "crates/protocol/src"), (f) => f.endsWith(".rs"))) {
    const prod = stripRustTestSection(fs.readFileSync(file, "utf8"));
    if (
      /\b(SessionRoster|RosterRow|LinkLevel|UpdateLinkLevel|SetSessionRoster|DEFAULT_SILENT_WAKE_MINUTES|roster_row_id|worktree_branch|worktree_base_branch|GrantHistory|DetachSession|history_source_id|WebDownloadInfo|WebDownloadStatus|WebDownloadList|WebDownloadRead|WebDownloadRemove|WebDownloadRequested|search_content|QuotaSource|LocalStats|local_stats)\b|\b(?:roster|detached)\s*:/.test(
        prod,
      )
    ) {
      fail("protocol-retired", `${rel(file)} 协议定义不允许回流已删除的类型、字段或命令`);
    }
  }
}

/** 校验双端 Tauri 原生壳注册命令与 bridge/tauri.ts 调用清单双向一致，阻断假命令桩与死 IPC。 */
export function checkTauriCommandContract(root, fail) {
  const tauriTs = path.join(root, "clients/ui/src/bridge/tauri.ts");
  const desktopLib = path.join(root, "clients/desktop/src-tauri/src/lib.rs");
  const mobileLib = path.join(root, "clients/mobile/src-tauri/src/lib.rs");
  for (const file of [tauriTs, desktopLib, mobileLib]) {
    if (!fs.existsSync(file)) {
      fail("tauri-cmd-sync", `缺少 IPC 契约文件 ${path.relative(root, file)}`);
      return;
    }
  }

  const extractRegistered = (file) => {
    const text = fs.readFileSync(file, "utf8").replace(/\/\/.*$/gm, "").replace(/\/\*[\s\S]*?\*\//g, "");
    const m = text.match(/tauri::generate_handler!\s*\[([\s\S]*?)\]/);
    if (!m) return new Set();
    return new Set([...m[1].matchAll(/\b(mesh_[a-z0-9_]+)\b/g)].map((x) => x[1]));
  };

  const tsText = fs.readFileSync(tauriTs, "utf8");
  const invoked = new Set([...tsText.matchAll(/\binvoke(?:<[^>]*>)?\(\s*["'](mesh_[a-z0-9_]+)["']/g)].map((x) => x[1]));
  const desktopCmds = extractRegistered(desktopLib);
  const mobileCmds = extractRegistered(mobileLib);
  // 除显式平台专属命令外，每条前端调用都必须在两个原生壳分别注册。
  const desktopOnly = new Set([
    "mesh_local_hub_status", "mesh_start_local_hub", "mesh_open_external", "mesh_notify",
    "mesh_open_local_path", "mesh_open_workspace_editor", "mesh_begin_save_file",
    "mesh_write_save_file_chunk", "mesh_finish_save_file", "mesh_abort_save_file",
  ]);
  const mobileOnly = new Set(["mesh_sync_notify_prefs", "mesh_set_active_session"]);
  for (const [label, cmds, excluded] of [
    ["desktop", desktopCmds, mobileOnly],
    ["mobile", mobileCmds, desktopOnly],
  ]) {
    for (const cmd of invoked) {
      if (!excluded.has(cmd) && !cmds.has(cmd)) {
        fail("tauri-cmd-sync", `clients/${label} 缺少 tauri.ts 调用的命令 ${cmd}`);
      }
    }
    for (const cmd of cmds) {
      if (excluded.has(cmd)) {
        fail("tauri-cmd-sync", `clients/${label} 禁止注册另一端专属命令 ${cmd}`);
      } else if (!invoked.has(cmd)) {
        fail("tauri-cmd-sync", `clients/${label} 注册了未被 tauri.ts 调用的死命令 ${cmd}`);
      }
    }
  }
}

/** 执行全部前端边界、协议产物、CSS 样式与测试类型守卫。 */
export function checkFrontendRules(root, walkFiles, rel, fail, stripRustTestSection) {
  const uiSrc = path.join(root, "clients/ui/src");
  if (!fs.existsSync(uiSrc)) return;

  checkProtocolSync(root, uiSrc, walkFiles, rel, fail, stripRustTestSection);

  // 确保 clients/ui/tsconfig.json 纳入 tests，防止单测类型漂移逃逸 tsc --noEmit。
  const tsconfigPath = path.join(root, "clients/ui/tsconfig.json");
  if (fs.existsSync(tsconfigPath)) {
    const tsconfig = JSON.parse(fs.readFileSync(tsconfigPath, "utf8"));
    const includes = Array.isArray(tsconfig.include) ? tsconfig.include : [];
    if (!includes.includes("tests")) {
      fail("ts-check-tests", "clients/ui/tsconfig.json 的 include 必须包含 \"tests\"，防止测试夹具字段漂移");
    }
  }

  // 全局 CSS 仅允许 reset.css 与 tokens.css，检查色值、字号/圆角令牌误用与触屏安全。
  const cssFiles = walkFiles(uiSrc, (f) => f.endsWith(".css"));
  const moduleCssFiles = [];
  for (const file of cssFiles) {
    const r = rel(file);
    const isAllowedGlobal =
      r === "clients/ui/src/styles/reset.css" || r === "clients/ui/src/styles/tokens.css";
    if (!isAllowedGlobal && !r.endsWith(".module.css")) {
      fail("css-module", `${r} 必须使用局部 .module.css，禁止新增全局样式文件`);
    }
    if (r.endsWith(".module.css")) moduleCssFiles.push(file);
    const content = fs.readFileSync(file, "utf8");
    const noComments = content.replace(/\/\*[\s\S]*?\*\//g, "");
    if (r !== "clients/ui/src/styles/tokens.css" && /#[0-9a-fA-F]{3,8}\b/.test(noComments)) {
      fail("css-token", `${r} 禁止硬编码十六进制色值，请使用 tokens.css 变量`);
    }
    if (!isAllowedGlobal) {
      if (/\bfont-size\s*:\s*\d+(?:\.\d+)?px\b/.test(noComments)) {
        fail("css-token", `${r} 禁止硬编码 font-size px，请使用 tokens.css 字号变量 var(--fs-*)`);
      }
      if (/\b(?:gap|row-gap|column-gap|padding|margin)\s*:[^;]*var\(--radius-/.test(noComments)) {
        fail("css-token", `${r} 禁止将圆角变量 var(--radius-*) 用作间距/边距`);
      }
    }
    checkCssTouchSafety(content, r, fail);
  }

  // TS/TSX 依赖方向、类型安全、CSS Modules 双向核对与 Zustand selector 稳定性检查。
  const readImports = createImportReader(root);
  const tsFiles = walkFiles(uiSrc, (f) => f.endsWith(".ts") || f.endsWith(".tsx"));
  const stateEdges = new Map();
  const cssUsage = new Map(moduleCssFiles.map((f) => [path.resolve(f), { imported: false, keys: new Set(), dynamic: false }]));
  for (const file of tsFiles) {
    const r = rel(file);
    if (r.startsWith("clients/ui/src/protocol/generated/")) continue;
    const content = fs.readFileSync(file, "utf8");
    checkTsDiscipline(content, r, fail);
    const noComments = content.replace(/\/\/.*$/gm, "").replace(/\/\*[\s\S]*?\*\//g, "");

    const eslintDisables = content.match(/eslint-disable(?:-next-line|-line)?\b/g) ?? [];
    const allowedEslintDisables = r === "clients/ui/src/views/chat/useChatScroll.ts" ? 2 : 0;
    if (eslintDisables.length > allowedEslintDisables) {
      fail(
        "ui-no-eslint-disable",
        `${r} 禁止新增 eslint-disable 抑制规则（发现 ${eslintDisables.length} 处，允许上限 ${allowedEslintDisables} 处），请修复真实 Hook 依赖`,
      );
    }
    if (/\bconsole\.(?:log|debug|info)\s*\(/.test(noComments)) {
      fail("ui-no-console-debug", `${r} 生产代码禁止残留 console.log/debug/info 调试输出`);
    }
    if (/\bcreateObjectURL\s*\(/.test(noComments) && !/\brevokeObjectURL\s*\(/.test(noComments)) {
      fail("ui-object-url-revoke", `${r} 调用了 createObjectURL 但未配对调用 revokeObjectURL，存在内存泄漏风险`);
    }

    if (r.endsWith(".tsx") && /\bstyle=\{\{/.test(content)) {
      fail("ui-no-inline-style", `${r} 禁止内联 style={{...}}，请使用 CSS Modules`);
    }
    if (r.endsWith(".tsx") && /#[0-9a-fA-F]{3,8}\b/.test(content)) {
      fail("ui-no-hard-color", `${r} 禁止在组件中硬编码色值`);
    }
    if (/^clients\/ui\/src\/(components|state|views)\//.test(r)) {
      const refs = readImports(content, file);
      const stateDeps = r.startsWith("clients/ui/src/state/") ? new Set() : null;
      if (stateDeps) stateEdges.set(r.slice("clients/ui/src/state/".length), stateDeps);
      for (const ref of refs) {
        checkLayerImport(r, ref, fail);
        if (stateDeps && !ref.typeOnly && ref.spec.startsWith(".")) {
          const resolved = path.posix.join(path.posix.dirname(r), ref.spec);
          if (resolved.startsWith("clients/ui/src/state/")) {
            const name = resolved.slice("clients/ui/src/state/".length);
            stateDeps.add(name.endsWith(".ts") ? name : `${name}.ts`);
          }
        }
      }
      if (/\bnew\s+WebSocket\s*\(/.test(noComments)) {
        fail("ui-layer", `${r} 禁止直接调用原生 WebSocket，必须经由 bridge/interface.ts`);
      }
    }
    if (r.startsWith("clients/ui/src/views/")) {
      if (/\binvoke\b/.test(content) && /from\s+["'][^"']*\/state\/connection["']/.test(content)) {
        const importInvoke = /import\s*\{[^}]*\binvoke\b[^}]*\}\s*from\s*["'][^"']*\/state\/connection["']/.test(content);
        if (importInvoke || /\bconn\.invoke\s*\(/.test(content)) {
          fail("ui-layer", `${r} 视图层禁止直接调用底层 invoke RPC，请归口到 state/ 操作函数`);
        }
      }
    }
    if (!r.startsWith("clients/ui/src/bridge/") && /\b__mesh[A-Za-z0-9_]*\b|["']mesh-host-resume["']/.test(content)) {
      fail("ui-no-native-global", `${r} 禁止绕过 bridge/interface.ts 直接访问原生全局钩子或宿主事件`);
    }

    // 双向核对 CSS Modules 类名引用
    for (const [, ident, cssSpec] of content.matchAll(/import\s+(\w+)\s+from\s+["']([^"']+\.module\.css)["']/g)) {
      const cssPath = path.resolve(path.dirname(file), cssSpec);
      if (!fs.existsSync(cssPath)) {
        fail("css-module-key", `${r} 引用的样式文件不存在: ${cssSpec}`);
        continue;
      }
      const usage = cssUsage.get(cssPath);
      if (usage) usage.imported = true;
      const cssText = fs.readFileSync(cssPath, "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
      const defined = new Set([...cssText.matchAll(/\.([A-Za-z_][A-Za-z0-9_-]*)/g)].map((m) => m[1]));
      const dotRefs = [...content.matchAll(new RegExp(`\\b${ident}\\.([A-Za-z_][A-Za-z0-9_]*)`, "g"))];
      const bracketRefs = [
        ...content.matchAll(new RegExp(`\\b${ident}\\[["']([A-Za-z_][A-Za-z0-9_-]*)["']\\]`, "g")),
      ];
      if (usage && new RegExp(`\\b${ident}\\[(?![\"'])`).test(content)) usage.dynamic = true;
      for (const [, key] of [...dotRefs, ...bracketRefs]) {
        usage?.keys.add(key);
        if (!defined.has(key)) {
          fail("css-module-key", `${r} 引用了未定义的样式类 ${ident}.${key}（${cssSpec} 中不存在 .${key}）`);
        }
      }
    }
    checkZustandSelectors(content, r, fail);
  }

  checkStateAcyclic(stateEdges, fail);

  // 反向核对孤立 .module.css 文件与未被引用的本地 CSS 类。
  for (const cssFile of moduleCssFiles) {
    const r = rel(cssFile);
    const usage = cssUsage.get(path.resolve(cssFile));
    if (!usage?.imported) {
      fail("css-unused-file", `${r} 未被任何组件导入，请清理死样式文件`);
      continue;
    }
    if (usage.dynamic) continue;
    const localClasses = extractLocalCssClasses(fs.readFileSync(cssFile, "utf8"));
    const unused = [...localClasses].filter((cls) => !usage.keys.has(cls));
    if (unused.length > 0) {
      fail("css-unused-class", `${r} 存在未被任何组件引用的死样式类: ${unused.map((c) => `.${c}`).join(", ")}`);
    }
  }

  // 前端测试同样遵守严禁 any / @ts-ignore 红线。
  for (const file of walkFiles(path.join(root, "clients/ui/tests"), (f) => f.endsWith(".ts") || f.endsWith(".tsx"))) {
    checkTsDiscipline(fs.readFileSync(file, "utf8"), rel(file), fail);
  }
}
