// 前端四层边界、协议产物、CSS Modules、Zustand 与 Tauri IPC 契约守卫。

import fs from "node:fs";
import path from "node:path";
import {
  checkCssTouchSafety,
  extractLocalCssClasses,
  stripCssComments,
} from "./cssAnalysis.mjs";
import { stripRustTriviaAndLiterals } from "./rust.mjs";
import {
  checkTsDiscipline,
  checkViewsNoDirectInvoke,
  checkZustandSelectors,
  extractCssModuleImports,
  hasInlineStyleAttr,
  scanTsSource,
} from "./uiAnalysis.mjs";
import {
  checkLayerImport,
  checkStateAcyclic,
  createImportReader,
  loadTypeScript,
  resolveStateImport,
} from "./uiImports.mjs";

const NATIVE_GLOBAL_RE =
  /\b(?:__mesh[A-Za-z0-9_]*|__TAURI_INTERNALS__|MeshAndroidHost|MeshAndroidUpdater|MeshAndroidBridge)\b|["']mesh-host-resume["']/;

/** 校验协议生成产物完整且全部可由 protocol/index.ts 可达，阻断删除 Rust 类型后的幽灵产物残留。 */
function checkProtocolSync(uiSrc, fail) {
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
    const text = stripRustTriviaAndLiterals(fs.readFileSync(file, "utf8"));
    const m = text.match(/tauri::generate_handler!\s*\[([\s\S]*?)\]/);
    if (!m) return new Set();
    return new Set([...m[1].matchAll(/\b(mesh_[a-z0-9_]+)\b/g)].map((x) => x[1]));
  };

  const tsText = fs.readFileSync(tauriTs, "utf8");
  const ts = loadTypeScript(root);
  const invoked = new Set();
  if (ts) {
    const sf = ts.createSourceFile("tauri.ts", tsText, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS);
    const visit = (node) => {
      if (
        ts.isCallExpression(node) &&
        ts.isIdentifier(node.expression) &&
        node.expression.text === "invoke" &&
        node.arguments.length > 0
      ) {
        const first = node.arguments[0];
        if (
          (ts.isStringLiteral(first) || ts.isNoSubstitutionTemplateLiteral(first)) &&
          /^mesh_[a-z0-9_]+$/.test(first.text)
        ) {
          invoked.add(first.text);
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(sf);
  } else {
    const { noComments } = scanTsSource(tsText, "tauri.ts", null);
    for (const [, cmd] of noComments.matchAll(/\binvoke(?:<[^>]*>)?\(\s*["'](mesh_[a-z0-9_]+)["']/g)) {
      invoked.add(cmd);
    }
  }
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

/** 校验单个 CSS 文件的模块化、色值令牌、历史字号别名与触屏安全。 */
export function checkCssFileRules(content, relPath, fail) {
  const isAllowedGlobal =
    relPath === "clients/ui/src/styles/reset.css" || relPath === "clients/ui/src/styles/tokens.css";
  if (!isAllowedGlobal && !relPath.endsWith(".module.css")) {
    fail("css-module", `${relPath} 必须使用局部 .module.css，禁止新增全局样式文件`);
  }
  const noComments = stripCssComments(content);
  if (relPath !== "clients/ui/src/styles/tokens.css") {
    if (/#[0-9a-fA-F]{3,8}\b/.test(noComments)) {
      fail("css-token", `${relPath} 禁止硬编码十六进制色值，请使用 tokens.css 变量`);
    }
    if (/\b(?:rgba?|hsla?|oklch)\s*\(/i.test(noComments)) {
      fail("css-token", `${relPath} 禁止硬编码 rgb()/hsl()/oklch() 色值，请统一收敛至 tokens.css`);
    }
  }
  if (/--fs-(?:xs|md)\b/.test(noComments)) {
    fail("css-token", `${relPath} 禁止使用已废弃字号别名 --fs-xs / --fs-md，请改用标准字阶 var(--fs-sm) / var(--fs-ui)`);
  }
  if (!isAllowedGlobal) {
    if (/\bfont-size\s*:\s*\d+(?:\.\d+)?px\b/.test(noComments)) {
      fail("css-token", `${relPath} 禁止硬编码 font-size px，请使用 tokens.css 字号变量 var(--fs-*)`);
    }
    if (/\b(?:gap|row-gap|column-gap|padding|margin)\s*:[^;]*var\(--radius-/.test(noComments)) {
      fail("css-token", `${relPath} 禁止将圆角变量 var(--radius-*) 用作间距/边距`);
    }
  }
  checkCssTouchSafety(content, relPath, fail);
}

/** 执行全部前端边界、协议产物、CSS 样式与测试类型守卫。 */
export function checkFrontendRules(root, walkFiles, rel, fail) {
  const uiRoot = path.join(root, "clients/ui");
  const uiSrc = path.join(uiRoot, "src");
  if (!fs.existsSync(uiSrc)) return;

  checkProtocolSync(uiSrc, fail);

  // 确保 clients/ui/tsconfig.json 纳入 tests，防止单测类型漂移逃逸 tsc --noEmit。
  const tsconfigPath = path.join(uiRoot, "tsconfig.json");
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
    if (r.endsWith(".module.css")) moduleCssFiles.push(file);
    checkCssFileRules(fs.readFileSync(file, "utf8"), r, fail);
  }

  // TS/TSX 依赖方向、类型安全、CSS Modules 双向核对与 Zustand selector 稳定性检查。
  const ts = loadTypeScript(root);
  const readImports = createImportReader(root);
  const tsFiles = walkFiles(uiSrc, (f) => f.endsWith(".ts") || f.endsWith(".tsx"));
  const stateFileSet = new Set(
    tsFiles
      .map((f) => rel(f))
      .filter((r) => r.startsWith("clients/ui/src/state/"))
      .map((r) => r.slice("clients/ui/src/state/".length)),
  );
  const stateEdges = new Map([...stateFileSet].map((name) => [name, new Set()]));
  const cssUsage = new Map(
    moduleCssFiles.map((f) => [path.resolve(f), { imported: false, keys: new Set(), dynamic: false }]),
  );

  for (const file of tsFiles) {
    const r = rel(file);
    if (r.startsWith("clients/ui/src/protocol/generated/")) continue;
    const content = fs.readFileSync(file, "utf8");
    checkTsDiscipline(content, r, fail, ts);
    const { code: stripped, noComments } = scanTsSource(content, r, ts);

    const eslintDisables = content.match(/eslint-disable(?:-next-line|-line)?\b/g) ?? [];
    if (eslintDisables.length > 0) {
      fail(
        "ui-no-eslint-disable",
        `${r} 禁止使用 eslint-disable 抑制规则（发现 ${eslintDisables.length} 处），请修复真实代码问题`,
      );
    }
    if (/\bconsole\.(?:log|debug|info)\s*\(/.test(stripped)) {
      fail("ui-no-console-debug", `${r} 生产代码禁止残留 console.log/debug/info 调试输出`);
    }
    if (/\bcreateObjectURL\s*\(/.test(stripped) && !/\brevokeObjectURL\s*\(/.test(stripped)) {
      fail("ui-object-url-revoke", `${r} 调用了 createObjectURL 但未配对调用 revokeObjectURL，存在内存泄漏风险`);
    }

    if (r.endsWith(".tsx") && hasInlineStyleAttr(content, r, ts)) {
      fail("ui-no-inline-style", `${r} 禁止内联 style 属性，请使用 CSS Modules`);
    }
    if (r.endsWith(".tsx") && /#[0-9a-fA-F]{3,8}\b/.test(noComments)) {
      fail("ui-no-hard-color", `${r} 禁止在组件中硬编码色值`);
    }

    const isLayerChecked =
      /^clients\/ui\/src\/(components|state|views|bridge)\//.test(r) ||
      r === "clients/ui/src/App.tsx" ||
      r === "clients/ui/src/main.tsx";
    if (isLayerChecked) {
      const refs = readImports(content, file);
      const stateKey = r.startsWith("clients/ui/src/state/")
        ? r.slice("clients/ui/src/state/".length)
        : null;
      const stateDeps = stateKey ? stateEdges.get(stateKey) : null;
      for (const ref of refs) {
        checkLayerImport(r, ref, fail);
        if (stateDeps && !ref.typeOnly && ref.spec.startsWith(".")) {
          const resolved = path.posix.join(path.posix.dirname(r), ref.spec);
          const depKey = resolveStateImport(resolved, stateFileSet);
          if (depKey) stateDeps.add(depKey);
        }
      }
      if (!r.startsWith("clients/ui/src/bridge/") && /\bnew\s+WebSocket\s*\(/.test(stripped)) {
        fail("ui-layer", `${r} 禁止直接调用原生 WebSocket，必须经由 bridge/interface.ts`);
      }
    }

    if (r.startsWith("clients/ui/src/views/")) {
      checkViewsNoDirectInvoke(content, r, fail, ts);
    }
    if (!r.startsWith("clients/ui/src/bridge/") && NATIVE_GLOBAL_RE.test(content)) {
      fail("ui-no-native-global", `${r} 禁止绕过 bridge/interface.ts 直接访问原生全局钩子或宿主事件`);
    }

    // 双向核对 CSS Modules 类名引用（先剥离 :global(...)，支持默认导入与 import * as）
    for (const { ident, spec: cssSpec } of extractCssModuleImports(content, r, ts)) {
      const cssPath = path.resolve(path.dirname(file), cssSpec);
      if (!fs.existsSync(cssPath)) {
        fail("css-module-key", `${r} 引用的样式文件不存在: ${cssSpec}`);
        continue;
      }
      const usage = cssUsage.get(cssPath);
      if (usage) usage.imported = true;
      const defined = extractLocalCssClasses(fs.readFileSync(cssPath, "utf8"));
      const escapedIdent = ident.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
      const dotRefs = [
        ...noComments.matchAll(
          new RegExp(`(?<![\\w$])${escapedIdent}\\.([A-Za-z_][A-Za-z0-9_]*)`, "g"),
        ),
      ];
      const bracketRefs = [
        ...noComments.matchAll(
          new RegExp(`(?<![\\w$])${escapedIdent}\\[["']([A-Za-z_][A-Za-z0-9_-]*)["']\\]`, "g"),
        ),
      ];
      if (usage && new RegExp(`(?<![\\w$])${escapedIdent}\\[(?![\"'])`).test(noComments)) {
        usage.dynamic = true;
      }
      for (const [, key] of [...dotRefs, ...bracketRefs]) {
        usage?.keys.add(key);
        if (!defined.has(key)) {
          fail("css-module-key", `${r} 引用了未定义的样式类 ${ident}.${key}（${cssSpec} 中不存在 .${key}）`);
        }
      }
    }
    checkZustandSelectors(content, r, fail, ts);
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

  // 前端测试与根配置文件（如 vite.config.ts / vitest.config.ts）同样遵守严禁 any / @ts-ignore 红线。
  for (const file of walkFiles(path.join(uiRoot, "tests"), (f) => f.endsWith(".ts") || f.endsWith(".tsx"))) {
    checkTsDiscipline(fs.readFileSync(file, "utf8"), rel(file), fail, ts);
  }
  for (const entry of fs.readdirSync(uiRoot, { withFileTypes: true })) {
    if (entry.isFile() && (entry.name.endsWith(".ts") || entry.name.endsWith(".tsx"))) {
      const full = path.join(uiRoot, entry.name);
      checkTsDiscipline(fs.readFileSync(full, "utf8"), rel(full), fail, ts);
    }
  }
}
