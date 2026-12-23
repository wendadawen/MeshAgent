// 前端四层边界、协议产物、CSS Modules、Zustand 与 Tauri IPC 契约守卫（复用已安装的 TypeScript AST）。

import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";

const NATIVE_GLOBAL_RE =
  /\b(?:__mesh[A-Za-z0-9_]*|__TAURI_INTERNALS__|MeshAndroidHost|MeshAndroidUpdater|MeshAndroidBridge)\b|["']mesh-host-resume["']/;
const ZUSTAND_HOOKS = new Set(["useMesh", "usePrefs", "useUpdater"]);
const UNSTABLE_ARRAY_METHODS = new Set([
  "filter", "map", "slice", "concat", "flat", "flatMap", "toSorted", "toReversed", "toSpliced", "with",
]);
const UNSTABLE_OBJECT_METHODS = new Set(["keys", "values", "entries", "assign", "fromEntries"]);
const UNSTABLE_CTORS = new Set(["Map", "Set", "Array", "Object"]);
const CSS_SKIP_AT_RE = /^@(?:-webkit-)?keyframes\b|^@(?:font-face|property)\b/i;
const CSS_LOCAL_AT_RE = /^@(?:media|supports|layer|container|scope|starting-style)\b/i;
const FORBID_LAYER_IMPORTS = {
  components: ["state", "bridge", "views"],
  bridge: ["state", "components", "views"],
  state: ["components", "views"],
};
const DESKTOP_ONLY_CMDS = new Set([
  "mesh_local_hub_status", "mesh_start_local_hub", "mesh_open_external", "mesh_notify",
  "mesh_open_local_path", "mesh_open_workspace_editor", "mesh_begin_save_file",
  "mesh_write_save_file_chunk", "mesh_finish_save_file", "mesh_abort_save_file",
]);
const MOBILE_ONLY_CMDS = new Set(["mesh_sync_notify_prefs", "mesh_set_active_session"]);

let cachedTs = null;
export function loadTypeScript(root) {
  if (cachedTs) return cachedTs;
  const tsDir = [
    path.join(root, "clients/node_modules/typescript"),
    path.join(root, "clients/ui/node_modules/typescript"),
  ].find((dir) => fs.existsSync(dir));
  if (!tsDir) throw new Error("未找到 TypeScript 依赖，请先运行 make install");
  return (cachedTs = createRequire(import.meta.url)(tsDir));
}

function parseTs(ts, relPath, content) {
  const kind = relPath.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
  return ts.createSourceFile(relPath, content, ts.ScriptTarget.Latest, true, kind);
}

// ---------- CSS 单趟块扫描（注释剥离、本地类名缓存、触屏 hover 校验） ----------

function stripCssComments(css) {
  return css.replace(/"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\/\*[\s\S]*?\*\//g, (m) =>
    m.startsWith("/*") ? m.replace(/[^\n]/g, "") || " " : m,
  );
}

function stripCssGlobalBlocks(css) {
  let out = "";
  for (let i = 0; i < css.length; ) {
    if (!css.startsWith(":global(", i)) {
      out += css[i++];
      continue;
    }
    let depth = 1;
    for (i += 8; i < css.length && depth > 0; i += 1) {
      if (css[i] === "(") depth += 1;
      else if (css[i] === ")") depth -= 1;
    }
  }
  return out;
}

function skipCssQuoted(text, i) {
  const q = text[i++];
  while (i < text.length && text[i] !== q) i += text[i] === "\\" ? 2 : 1;
  return i + 1;
}

function parseCssBlocks(text) {
  const blocks = [];
  for (let i = 0, n = text.length; i < n; ) {
    while (i < n && /\s/.test(text[i])) i += 1;
    if (i >= n) break;
    const start = i;
    let brace = -1;
    while (i < n) {
      if (text[i] === '"' || text[i] === "'") i = skipCssQuoted(text, i);
      else if (text[i] === "{") {
        brace = i;
        break;
      } else if (text[i++] === ";") break;
    }
    if (brace === -1) continue;
    let depth = 1;
    for (i = brace + 1; i < n && depth > 0; ) {
      if (text[i] === '"' || text[i] === "'") i = skipCssQuoted(text, i);
      else {
        if (text[i] === "{") depth += 1;
        else if (text[i] === "}") depth -= 1;
        i += 1;
      }
    }
    blocks.push({ header: text.slice(start, brace).trim(), body: text.slice(brace + 1, i - 1) });
  }
  return blocks;
}

function isSafeHoverMedia(header) {
  const list = header.replace(/^@media\b/i, "").trim().split(",").map((b) => b.trim()).filter(Boolean);
  return list.length > 0 && list.every((b) =>
    /\(\s*hover\s*:\s*hover\s*\)/i.test(b) &&
    !/^\s*not\b/i.test(b) &&
    !/\bnot\s*\([^)]*\bhover\s*:\s*hover\b/i.test(b) &&
    !/\bor\b/i.test(b),
  );
}

/** 单趟校验 CSS 规则并同时提取本地类名集合。 */
function inspectCssFile(content, relPath, fail) {
  const isAllowedGlobal =
    relPath === "clients/ui/src/styles/reset.css" || relPath === "clients/ui/src/styles/tokens.css";
  if (!isAllowedGlobal && !relPath.endsWith(".module.css")) {
    fail("css-module", `${relPath} 必须使用局部 .module.css`);
  }
  const clean = stripCssComments(content);
  if (relPath !== "clients/ui/src/styles/tokens.css" &&
    (/#[0-9a-fA-F]{3,8}\b/.test(clean) || /\b(?:rgba?|hsla?|oklch)\s*\(/i.test(clean))) {
    fail("css-token", `${relPath} 禁止硬编码色值，请使用 tokens.css 变量`);
  }
  if (/--fs-(?:xs|md)\b/.test(clean)) {
    fail("css-token", `${relPath} 禁止使用已废弃字号别名 --fs-xs / --fs-md`);
  }
  if (!isAllowedGlobal) {
    if (/\bfont-size\s*:\s*\d+(?:\.\d+)?px\b/.test(clean)) {
      fail("css-token", `${relPath} 禁止硬编码 font-size px，请使用 var(--fs-*)`);
    }
    if (/\b(?:gap|row-gap|column-gap|padding|margin)\s*:[^;]*var\(--radius-/.test(clean)) {
      fail("css-token", `${relPath} 禁止将圆角变量 var(--radius-*) 用作间距/边距`);
    }
  }
  const unquoted = clean.replace(/"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'/g, '""');
  const declaredVars = new Set();
  for (const [, name] of unquoted.matchAll(/(?:^|[;{\s])(--[A-Za-z0-9_-]+)\s*:/gm)) {
    declaredVars.add(name);
  }
  const bareVarRefs = new Set();
  for (const [, name] of unquoted.matchAll(/\bvar\(\s*(--[A-Za-z0-9_-]+)\s*\)/g)) {
    bareVarRefs.add(name);
  }
  const defined = new Set();
  const scan = (text, safe, collectClasses) => {
    for (const { header, body } of parseCssBlocks(text)) {
      if (CSS_SKIP_AT_RE.test(header)) continue;
      if (header.startsWith("@")) {
        const nextSafe = /^@media\b/i.test(header) ? safe || isSafeHoverMedia(header) : safe;
        scan(body, nextSafe, collectClasses && CSS_LOCAL_AT_RE.test(header));
        continue;
      }
      if (!safe && /:hover\b/.test(header)) {
        fail("css-touch-safe", `${relPath} 存在裸 :hover 规则，请放进 @media (hover: hover)`);
      }
      if (!safe && /::-webkit-scrollbar/.test(header)) {
        fail("css-touch-safe", `${relPath} 存在裸 ::-webkit-scrollbar，请放进 @media (hover: hover)`);
      }
      if (collectClasses) {
        for (const [, cls] of stripCssGlobalBlocks(header).matchAll(/\.([A-Za-z_][A-Za-z0-9_-]*)/g)) {
          defined.add(cls);
        }
      }
      if (body.includes("{")) scan(body, safe, collectClasses);
    }
  };
  scan(clean, false, true);
  return { defined, declaredVars, bareVarRefs };
}

// ---------- TypeScript AST 检查（类型纪律、层级、Zustand、样式与调用） ----------

function unwrapExpr(ts, expr) {
  while (expr && (ts.isParenthesizedExpression(expr) || ts.isAsExpression(expr) ||
    ts.isSatisfiesExpression(expr) || ts.isNonNullExpression(expr) || ts.isTypeAssertionExpression(expr))) {
    expr = expr.expression;
  }
  return expr;
}

function isPrimitiveLiteral(ts, node) {
  const e = unwrapExpr(ts, node);
  if (!e) return false;
  return ts.isNumericLiteral(e) || ts.isStringLiteral(e) || ts.isNoSubstitutionTemplateLiteral(e) ||
    ts.isBigIntLiteral(e) || e.kind === ts.SyntaxKind.TrueKeyword || e.kind === ts.SyntaxKind.FalseKeyword ||
    e.kind === ts.SyntaxKind.NullKeyword || (ts.isIdentifier(e) && e.text === "undefined") ||
    (ts.isPrefixUnaryExpression(e) && ts.isNumericLiteral(e.operand));
}

function isUnstableSelector(ts, node, locals, seen = new Set()) {
  const e = unwrapExpr(ts, node);
  if (!e) return false;
  if (ts.isIdentifier(e) && locals.has(e.text) && !seen.has(e.text)) {
    return isUnstableSelector(ts, locals.get(e.text), locals, new Set([...seen, e.text]));
  }
  if (ts.isObjectLiteralExpression(e) || ts.isArrayLiteralExpression(e)) return true;
  if (ts.isNewExpression(e) && ts.isIdentifier(e.expression) && UNSTABLE_CTORS.has(e.expression.text)) return true;
  if (ts.isConditionalExpression(e)) {
    return isUnstableSelector(ts, e.whenTrue, locals, seen) || isUnstableSelector(ts, e.whenFalse, locals, seen);
  }
  if (ts.isBinaryExpression(e) && [
    ts.SyntaxKind.QuestionQuestionToken, ts.SyntaxKind.BarBarToken, ts.SyntaxKind.AmpersandAmpersandToken,
  ].includes(e.operatorToken.kind)) {
    return isUnstableSelector(ts, e.left, locals, seen) || isUnstableSelector(ts, e.right, locals, seen);
  }
  if (ts.isCallExpression(e) && ts.isPropertyAccessExpression(e.expression)) {
    const method = e.expression.name.text;
    const recv = unwrapExpr(ts, e.expression.expression);
    if (UNSTABLE_ARRAY_METHODS.has(method)) return true;
    if (method === "reduce" || method === "reduceRight") return e.arguments.length < 2 || !isPrimitiveLiteral(ts, e.arguments[1]);
    if (ts.isIdentifier(recv) && recv.text === "Object" && UNSTABLE_OBJECT_METHODS.has(method)) return true;
    if (ts.isIdentifier(recv) && recv.text === "Array" && (method === "from" || method === "of")) return true;
  }
  return false;
}

function checkTsDiscipline(ts, sf, content, relPath, fail) {
  let hasAny = false;
  const visit = (node) => {
    if (hasAny) return;
    if (node.kind === ts.SyntaxKind.AnyKeyword) {
      hasAny = true;
      return;
    }
    if (ts.isHeritageClause(node)) {
      for (const t of node.types) {
        const expr = unwrapExpr(ts, t.expression);
        if (expr && ts.isIdentifier(expr) && expr.text === "any") {
          hasAny = true;
          return;
        }
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);
  if (hasAny) fail("ts-no-any", `${relPath} 禁止使用 any 类型`);

  const scanner = ts.createScanner(ts.ScriptTarget.Latest, false, ts.LanguageVariant.Standard, content);
  for (let tok = scanner.scan(); tok !== ts.SyntaxKind.EndOfFileToken; tok = scanner.scan()) {
    if ((tok === ts.SyntaxKind.SingleLineCommentTrivia || tok === ts.SyntaxKind.MultiLineCommentTrivia) &&
      /@ts-(?:ignore|expect-error|nocheck)\b/.test(scanner.getTokenText())) {
      fail("ts-no-ignore", `${relPath} 禁止使用 @ts-ignore / @ts-expect-error / @ts-nocheck`);
      break;
    }
  }
}

function checkLayerImport(file, { spec, typeOnly }, fail) {
  const source = file.split("/")[3];
  if (!spec.startsWith(".")) {
    if (source !== "bridge" && spec.startsWith("@tauri-apps/")) {
      fail("ui-layer", `${file} 禁止直接引用 Tauri API: ${spec}`);
    }
    return;
  }
  const resolved = path.posix.join(path.posix.dirname(file), spec);
  if (!file.startsWith("clients/ui/src/protocol/") &&
    (resolved === "clients/ui/src/protocol/generated" || resolved.startsWith("clients/ui/src/protocol/generated/"))) {
    fail("ui-layer", `${file} 禁止绕过 protocol/index.ts 直接导入 ${spec}`);
  }
  const target = resolved.split("/")[3];
  if (FORBID_LAYER_IMPORTS[source]?.includes(target)) {
    const verb = source === "components" ? "纯展示组件禁止引用" : source === "bridge" ? "桥接层禁止反向引用" : "状态层禁止反向引用";
    fail("ui-layer", `${file} ${verb} ${spec}`);
  } else if (source === "state" && target === "bridge" &&
    resolved !== "clients/ui/src/bridge/interface" && resolved !== "clients/ui/src/bridge/interface.ts") {
    fail("ui-layer", `${file} 状态层仅允许引用 bridge/interface`);
  } else if (source === "views" && target === "bridge" && !typeOnly) {
    fail("ui-layer", `${file} 视图层禁止运行时导入 ${spec}，必须经由 state/`);
  }
}

function checkStateAcyclic(edges, fail) {
  const visiting = new Set();
  const done = new Set();
  const stack = [];
  const dfs = (u) => {
    visiting.add(u);
    stack.push(u);
    for (const v of edges.get(u) ?? []) {
      if (visiting.has(v)) {
        fail("ui-state-acyclic", `clients/ui/src/state/ 禁止运行时循环依赖：${stack.slice(stack.indexOf(v)).join(" -> ")} -> ${v}`);
      } else if (!done.has(v)) dfs(v);
    }
    stack.pop();
    visiting.delete(u);
    done.add(u);
  };
  for (const node of [...edges.keys()].sort()) {
    if (!done.has(node)) dfs(node);
  }
}

function checkProtocolSync(uiSrc, fail) {
  const genDir = path.join(uiSrc, "protocol/generated");
  for (const req of [
    "Command.ts", "Reply.ts", "EventEnvelope.ts", "Session.ts", "CollabChild.ts", "CollabTurn.ts", "ExternalMcpServer.ts",
  ]) {
    if (!fs.existsSync(path.join(genDir, req))) {
      fail("protocol-sync", `缺少自动生成的协议类型文件 protocol/generated/${req}`);
    }
  }
  const genFiles = fs.readdirSync(genDir).filter((f) => f.endsWith(".ts"));
  const genSet = new Set(genFiles);
  const reachable = new Set();
  const queue = [];
  const enqueue = (text, re, strict) => {
    for (const [, dep] of text.matchAll(re)) {
      const file = dep.endsWith(".ts") ? dep : `${dep}.ts`;
      if (!genSet.has(file)) {
        if (strict) fail("protocol-sync", `protocol/index.ts 引用了不存在的 ${file}`);
      } else if (!reachable.has(file)) {
        reachable.add(file);
        queue.push(file);
      }
    }
  };
  enqueue(fs.readFileSync(path.join(uiSrc, "protocol/index.ts"), "utf8"), /from\s+["']\.\/generated\/([^"']+)["']/g, true);
  while (queue.length > 0) {
    enqueue(fs.readFileSync(path.join(genDir, queue.pop()), "utf8"), /from\s+["']\.\/([^"']+)["']/g, false);
  }
  for (const file of genFiles) {
    if (!reachable.has(file)) fail("protocol-ghost", `protocol/generated/${file} 未被 protocol/index.ts 导出或引用`);
  }
}

export function checkTauriCommandContract(root, fail) {
  const ts = loadTypeScript(root);
  const sf = parseTs(ts, "tauri.ts", fs.readFileSync(path.join(root, "clients/ui/src/bridge/tauri.ts"), "utf8"));
  const invoked = new Set();
  const visit = (node) => {
    const first = ts.isCallExpression(node) && ts.isIdentifier(node.expression) && node.expression.text === "invoke"
      ? node.arguments[0] : null;
    if (first && (ts.isStringLiteral(first) || ts.isNoSubstitutionTemplateLiteral(first)) && /^mesh_[a-z0-9_]+$/.test(first.text)) {
      invoked.add(first.text);
    }
    ts.forEachChild(node, visit);
  };
  visit(sf);

  for (const [label, file, excluded] of [
    ["desktop", "clients/desktop/src-tauri/src/lib.rs", MOBILE_ONLY_CMDS],
    ["mobile", "clients/mobile/src-tauri/src/lib.rs", DESKTOP_ONLY_CMDS],
  ]) {
    const text = fs.readFileSync(path.join(root, file), "utf8").replace(/\/\/[^\n]*/g, "");
    const m = text.match(/tauri::generate_handler!\s*\[([\s\S]*?)\]/);
    const cmds = new Set(m ? [...m[1].matchAll(/\b(mesh_[a-z0-9_]+)\b/g)].map((x) => x[1]) : []);
    for (const cmd of invoked) {
      if (!excluded.has(cmd) && !cmds.has(cmd)) fail("tauri-cmd-sync", `clients/${label} 缺少命令 ${cmd}`);
    }
    for (const cmd of cmds) {
      if (excluded.has(cmd)) fail("tauri-cmd-sync", `clients/${label} 禁止注册另一端专属命令 ${cmd}`);
      else if (!invoked.has(cmd)) fail("tauri-cmd-sync", `clients/${label} 注册了未调用的死命令 ${cmd}`);
    }
  }
}

function recordCssKey(cssUsage, info, key, label, relPath, fail) {
  cssUsage.get(info.cssPath)?.keys.add(key);
  if (!info.defined.has(key)) fail("css-module-key", `${relPath} 引用了未定义的样式类 ${label}`);
}

function hasUnstableZustandReturn(ts, fn) {
  const locals = new Map();
  const rets = [];
  if (ts.isBlock(fn.body)) {
    const collect = (st) => {
      if (ts.isFunctionLike(st) || ts.isClassLike(st)) return;
      if (ts.isVariableDeclaration(st) && ts.isIdentifier(st.name) && st.initializer) locals.set(st.name.text, st.initializer);
      else if (ts.isReturnStatement(st) && st.expression) rets.push(st.expression);
      ts.forEachChild(st, collect);
    };
    ts.forEachChild(fn.body, collect);
  } else rets.push(fn.body);
  return rets.some((ret) => isUnstableSelector(ts, ret, locals));
}

export function checkFrontendRules(root, walkFiles, rel, fail) {
  const uiRoot = path.join(root, "clients/ui");
  const uiSrc = path.join(uiRoot, "src");
  if (!fs.existsSync(uiSrc)) return;
  const ts = loadTypeScript(root);

  checkProtocolSync(uiSrc, fail);
  const tsconfig = JSON.parse(fs.readFileSync(path.join(uiRoot, "tsconfig.json"), "utf8"));
  if (!Array.isArray(tsconfig.include) || !tsconfig.include.includes("tests")) {
    fail("ts-check-tests", 'clients/ui/tsconfig.json 的 include 必须包含 "tests"');
  }

  const moduleCssFiles = [];
  const cssClasses = new Map();
  const definedCssVars = new Set();
  const cssVarRefs = new Map();
  for (const file of walkFiles(uiSrc, (f) => f.endsWith(".css"))) {
    const r = rel(file);
    const { defined, declaredVars, bareVarRefs } = inspectCssFile(
      fs.readFileSync(file, "utf8"),
      r,
      fail,
    );
    for (const v of declaredVars) definedCssVars.add(v);
    if (bareVarRefs.size > 0) cssVarRefs.set(r, bareVarRefs);
    if (r.endsWith(".module.css")) {
      moduleCssFiles.push(file);
      cssClasses.set(path.resolve(file), defined);
    }
  }
  const cssUsage = new Map(
    moduleCssFiles.map((f) => [path.resolve(f), { imported: false, keys: new Set(), dynamic: false }]),
  );

  const tsFiles = walkFiles(uiSrc, (f) => f.endsWith(".ts") || f.endsWith(".tsx"));
  const stateFiles = new Set(
    tsFiles.map((f) => rel(f)).filter((r) => r.startsWith("clients/ui/src/state/")).map((r) => r.slice(21)),
  );
  const stateEdges = new Map([...stateFiles].map((n) => [n, new Set()]));

  for (const file of tsFiles) {
    const r = rel(file);
    if (r.startsWith("clients/ui/src/protocol/generated/")) continue;
    const content = fs.readFileSync(file, "utf8");
    const sf = parseTs(ts, r, content);
    checkTsDiscipline(ts, sf, content, r, fail);

    if (/eslint-disable(?:-next-line|-line)?\b/.test(content)) {
      fail("ui-no-eslint-disable", `${r} 禁止使用 eslint-disable`);
    }
    if (!r.startsWith("clients/ui/src/bridge/") && NATIVE_GLOBAL_RE.test(content)) {
      fail("ui-no-native-global", `${r} 禁止绕过 bridge/interface.ts 访问原生全局钩子`);
    }

    const isLayerChecked = /^clients\/ui\/src\/(components|state|views|bridge)\//.test(r) ||
      r === "clients/ui/src/App.tsx" || r === "clients/ui/src/main.tsx";
    const stateDeps = r.startsWith("clients/ui/src/state/") ? stateEdges.get(r.slice(21)) : null;
    const cssIdents = new Map();
    const connNamespaces = new Set();
    let hasCreateObjUrl = false;
    let hasRevokeObjUrl = false;

    const visit = (node) => {
      if (ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) {
        const specNode = node.moduleSpecifier;
        if (specNode && ts.isStringLiteralLike(specNode)) {
          const spec = specNode.text;
          const clause = ts.isImportDeclaration(node) ? node.importClause : node;
          const bindings = ts.isImportDeclaration(node) ? clause?.namedBindings : node.exportClause;
          const elems = bindings?.elements;
          const typeOnly = Boolean(clause?.isTypeOnly || (!clause?.name && elems?.length > 0 && elems.every((e) => e.isTypeOnly)));
          if (isLayerChecked) {
            checkLayerImport(r, { spec, typeOnly }, fail);
            if (stateDeps && !typeOnly && spec.startsWith(".")) {
              const resolved = path.posix.join(path.posix.dirname(r), spec).replace(/^clients\/ui\/src\/state\//, "");
              for (const cand of [resolved, `${resolved}.ts`, `${resolved}.tsx`, `${resolved}/index.ts`]) {
                if (stateFiles.has(cand)) stateDeps.add(cand);
              }
            }
          }
          if (ts.isImportDeclaration(node) && !typeOnly && spec.endsWith(".module.css")) {
            const cssPath = path.resolve(path.dirname(file), spec);
            const defined = cssClasses.get(cssPath);
            if (!defined) fail("css-module-key", `${r} 引用的样式文件不存在: ${spec}`);
            else {
              const ident = clause?.name?.text ?? (bindings && ts.isNamespaceImport(bindings) ? bindings.name.text : null);
              if (ident) cssIdents.set(ident, { cssPath, defined });
              const usage = cssUsage.get(cssPath);
              if (usage) usage.imported = true;
            }
          }
          if (ts.isImportDeclaration(node) && !typeOnly && r.startsWith("clients/ui/src/views/") &&
            /\/state\/connection(?:\.[cm]?[jt]s)?$/.test(spec)) {
            if (bindings && ts.isNamespaceImport(bindings)) connNamespaces.add(bindings.name.text);
            else if (bindings && ts.isNamedImports(bindings)) {
              for (const el of bindings.elements) {
                if (!el.isTypeOnly && (el.propertyName ?? el.name).text === "invoke") {
                  fail("ui-layer", `${r} 视图层禁止直接导入底层 invoke RPC`);
                }
              }
            }
          }
        }
      } else if (ts.isCallExpression(node) && node.expression.kind === ts.SyntaxKind.ImportKeyword && isLayerChecked) {
        const arg = node.arguments[0];
        if (arg && ts.isStringLiteralLike(arg)) checkLayerImport(r, { spec: arg.text, typeOnly: false }, fail);
      } else if (ts.isNewExpression(node) && ts.isIdentifier(node.expression) && node.expression.text === "WebSocket") {
        if (isLayerChecked && !r.startsWith("clients/ui/src/bridge/")) {
          fail("ui-layer", `${r} 禁止直接调用原生 WebSocket`);
        }
      } else if (ts.isJsxAttribute(node) && r.endsWith(".tsx") && ts.isIdentifier(node.name) && node.name.text === "style") {
        fail("ui-no-inline-style", `${r} 禁止内联 style 属性，请使用 CSS Modules`);
      } else if (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node)) {
        if (r.endsWith(".tsx") && /#[0-9a-fA-F]{3,8}\b/.test(node.text)) {
          fail("ui-no-hard-color", `${r} 禁止在组件中硬编码色值`);
        }
        if (
          /^--[A-Za-z0-9_-]+$/.test(node.text) &&
          !(
            ts.isCallExpression(node.parent) &&
            ts.isPropertyAccessExpression(node.parent.expression) &&
            node.parent.expression.name.text === "getPropertyValue"
          )
        ) {
          definedCssVars.add(node.text);
        }
      } else if (ts.isPropertyAccessExpression(node) && ts.isIdentifier(node.expression)) {
        const obj = node.expression.text;
        const prop = node.name.text;
        if (obj === "console" && ["log", "debug", "info"].includes(prop)) {
          fail("ui-no-console-debug", `${r} 生产代码禁止残留 console.${prop}`);
        }
        if (prop === "createObjectURL") hasCreateObjUrl = true;
        if (prop === "revokeObjectURL") hasRevokeObjUrl = true;
        if (connNamespaces.has(obj) && prop === "invoke") {
          fail("ui-layer", `${r} 视图层禁止经由命名空间调用底层 invoke RPC`);
        }
        const cssInfo = cssIdents.get(obj);
        if (cssInfo) recordCssKey(cssUsage, cssInfo, prop, `${obj}.${prop}`, r, fail);
      } else if (ts.isElementAccessExpression(node) && ts.isIdentifier(node.expression) && cssIdents.has(node.expression.text)) {
        const cssInfo = cssIdents.get(node.expression.text);
        const arg = node.argumentExpression;
        if (ts.isStringLiteral(arg) || ts.isNoSubstitutionTemplateLiteral(arg)) {
          recordCssKey(cssUsage, cssInfo, arg.text, arg.text, r, fail);
        } else {
          const usage = cssUsage.get(cssInfo.cssPath);
          if (usage) usage.dynamic = true;
        }
      } else if (ts.isCallExpression(node) && ts.isIdentifier(node.expression) && ZUSTAND_HOOKS.has(node.expression.text) && node.arguments.length > 0) {
        const fn = unwrapExpr(ts, node.arguments[0]);
        if (fn && (ts.isArrowFunction(fn) || ts.isFunctionExpression(fn)) && hasUnstableZustandReturn(ts, fn)) {
          const lineNo = sf.getLineAndCharacterOfPosition(node.getStart(sf)).line + 1;
          fail("zustand-stable-selector", `${r}:${lineNo} Zustand selector 禁止直接返回新对象/数组/集合`);
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(sf);

    if (hasCreateObjUrl && !hasRevokeObjUrl) {
      fail("ui-object-url-revoke", `${r} 调用了 createObjectURL 但未配对调用 revokeObjectURL`);
    }
  }

  checkStateAcyclic(stateEdges, fail);

  for (const [r, refs] of cssVarRefs) {
    const missing = [...refs].filter((v) => !definedCssVars.has(v));
    if (missing.length > 0) {
      fail("css-token-defined", `${r} 引用了未定义的 CSS 变量: ${missing.join(", ")}`);
    }
  }

  for (const cssFile of moduleCssFiles) {
    const abs = path.resolve(cssFile);
    const r = rel(cssFile);
    const usage = cssUsage.get(abs);
    if (!usage?.imported) fail("css-unused-file", `${r} 未被任何组件导入，请清理死样式文件`);
    else if (!usage.dynamic) {
      const unused = [...(cssClasses.get(abs) ?? [])].filter((c) => !usage.keys.has(c));
      if (unused.length > 0) fail("css-unused-class", `${r} 存在未使用的样式类: ${unused.map((c) => `.${c}`).join(", ")}`);
    }
  }

  // 测试与根 TS 配置文件同样禁止 any / @ts-ignore
  const extraTs = [
    ...walkFiles(path.join(uiRoot, "tests"), (f) => f.endsWith(".ts") || f.endsWith(".tsx")),
    ...fs.readdirSync(uiRoot, { withFileTypes: true }).filter((e) => e.isFile() && /\.[jt]sx?$/.test(e.name)).map((e) => path.join(uiRoot, e.name)),
  ];
  for (const file of extraTs) {
    const content = fs.readFileSync(file, "utf8");
    const r = rel(file);
    checkTsDiscipline(ts, parseTs(ts, r, content), content, r, fail);
  }
}
