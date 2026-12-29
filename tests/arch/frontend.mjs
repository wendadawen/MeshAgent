// 前端分层单向边界、协议产物、TypeScript 纪律与 Zustand 稳定选择器守卫（复用 TypeScript AST）。

import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import {
  bindCssModuleImport,
  collectCssInventory,
  collectStyleSetPropertyVar,
  finalizeCssChecks,
  recordCssKey,
} from "./frontendCss.mjs";
import {
  evalStaticString,
  getAccessPropName,
  HARD_COLOR_RE,
  hasStylePropInObject,
  isBindingExtractingInvoke,
  isCreateElementCall,
  isJsxFile,
  isScriptFile,
  isStateConnectionSpec,
  normalizeImportSpec,
  resolveStateCandidates,
  unwrapExpr,
} from "./frontendHelpers.mjs";

const NATIVE_GLOBAL_RE =
  /\b(?:__mesh[A-Za-z0-9_]*|__MESH_ELECTRON__|__TAURI__|__TAURI_INTERNALS__|__TAURI_METADATA__|__TAURI_IPC__|__TAURI_POST_MESSAGE__|__TAURI_EVENT_PLUGIN_INTERNALS__|MeshAndroidHost|MeshAndroidUpdater|MeshAndroidBridge)\b/;
const NATIVE_GLOBAL_IDENT_RE =
  /^(?:__mesh[A-Za-z0-9_]*|__MESH_ELECTRON__|__TAURI__|__TAURI_INTERNALS__|__TAURI_METADATA__|__TAURI_IPC__|__TAURI_POST_MESSAGE__|__TAURI_EVENT_PLUGIN_INTERNALS__|MeshAndroidHost|MeshAndroidUpdater|MeshAndroidBridge)$/;
const ZUSTAND_HOOKS = new Set([
  "useMesh",
  "usePrefs",
  "useUpdater",
  "useQueueMetaStore",
  "useCodeReader",
  "usePendingSendsStore",
  "usePendingModels",
  "useDesktopBrowser",
]);
const UNSTABLE_ARRAY_METHODS = new Set([
  "filter",
  "map",
  "slice",
  "concat",
  "flat",
  "flatMap",
  "sort",
  "toSorted",
  "toReversed",
  "toSpliced",
  "with",
]);
const UNSTABLE_OBJECT_METHODS = new Set(["keys", "values", "entries", "assign", "fromEntries"]);
const UNSTABLE_CTORS = new Set(["Map", "Set", "Array", "Object", "Date"]);
const FORBID_LAYER_IMPORTS = {
  components: ["state", "bridge", "views"],
  bridge: ["state", "components", "views"],
  state: ["components", "views"],
};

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

export function parseTs(ts, relPath, content) {
  const lower = relPath.toLowerCase();
  const kind = lower.endsWith(".tsx")
    ? ts.ScriptKind.TSX
    : lower.endsWith(".jsx")
      ? ts.ScriptKind.JSX
      : /\.[cm]?js$/.test(lower)
        ? ts.ScriptKind.JS
        : ts.ScriptKind.TS;
  return ts.createSourceFile(relPath, content, ts.ScriptTarget.Latest, true, kind);
}

function isPrimitiveLiteral(ts, node) {
  const e = unwrapExpr(ts, node);
  if (!e) return false;
  return (
    ts.isNumericLiteral(e) ||
    ts.isStringLiteral(e) ||
    ts.isNoSubstitutionTemplateLiteral(e) ||
    ts.isBigIntLiteral(e) ||
    e.kind === ts.SyntaxKind.TrueKeyword ||
    e.kind === ts.SyntaxKind.FalseKeyword ||
    e.kind === ts.SyntaxKind.NullKeyword ||
    (ts.isIdentifier(e) && e.text === "undefined") ||
    (ts.isPrefixUnaryExpression(e) && ts.isNumericLiteral(e.operand))
  );
}

const GLOBAL_RECEIVERS = new Set(["window", "globalThis", "self"]);

function isNamedOrGlobal(ts, expr, name) {
  const e = unwrapExpr(ts, expr);
  if (!e) return false;
  if (ts.isIdentifier(e) && e.text === name) return true;
  if (ts.isPropertyAccessExpression(e) || ts.isElementAccessExpression(e)) {
    const recv = unwrapExpr(ts, e.expression);
    return Boolean(
      recv &&
        ts.isIdentifier(recv) &&
        GLOBAL_RECEIVERS.has(recv.text) &&
        getAccessPropName(ts, e) === name,
    );
  }
  return false;
}

export { getAccessPropName, hasStylePropInObject, isNamedOrGlobal };

function isUnstableSelector(ts, node, locals, seen = new Set()) {
  const e = unwrapExpr(ts, node);
  if (!e) return false;
  if (ts.isIdentifier(e) && locals.has(e.text) && !seen.has(e.text)) {
    return isUnstableSelector(ts, locals.get(e.text), locals, new Set([...seen, e.text]));
  }
  if (ts.isObjectLiteralExpression(e) || ts.isArrayLiteralExpression(e)) return true;
  if (
    ts.isNewExpression(e) &&
    ts.isIdentifier(e.expression) &&
    UNSTABLE_CTORS.has(e.expression.text)
  )
    return true;
  if (ts.isConditionalExpression(e)) {
    return (
      isUnstableSelector(ts, e.whenTrue, locals, seen) ||
      isUnstableSelector(ts, e.whenFalse, locals, seen)
    );
  }
  if (
    ts.isBinaryExpression(e) &&
    [
      ts.SyntaxKind.QuestionQuestionToken,
      ts.SyntaxKind.BarBarToken,
      ts.SyntaxKind.AmpersandAmpersandToken,
    ].includes(e.operatorToken.kind)
  ) {
    return (
      isUnstableSelector(ts, e.left, locals, seen) || isUnstableSelector(ts, e.right, locals, seen)
    );
  }
  if (
    ts.isCallExpression(e) &&
    (ts.isPropertyAccessExpression(e.expression) || ts.isElementAccessExpression(e.expression))
  ) {
    const method = getAccessPropName(ts, e.expression);
    const recv = unwrapExpr(ts, e.expression.expression);
    if (method && UNSTABLE_ARRAY_METHODS.has(method)) return true;
    if (method === "reduce" || method === "reduceRight")
      return e.arguments.length < 2 || !isPrimitiveLiteral(ts, e.arguments[1]);
    if (
      method &&
      ts.isIdentifier(recv) &&
      recv.text === "Object" &&
      UNSTABLE_OBJECT_METHODS.has(method)
    )
      return true;
    if (ts.isIdentifier(recv) && recv.text === "Array" && (method === "from" || method === "of"))
      return true;
  }
  return false;
}

export function hasUnstableZustandReturn(ts, fn) {
  const locals = new Map();
  const rets = [];
  if (ts.isBlock(fn.body)) {
    const collect = (st) => {
      if (ts.isFunctionLike(st) || ts.isClassLike(st)) return;
      if (ts.isVariableDeclaration(st) && ts.isIdentifier(st.name) && st.initializer)
        locals.set(st.name.text, st.initializer);
      else if (ts.isReturnStatement(st) && st.expression) rets.push(st.expression);
      ts.forEachChild(st, collect);
    };
    ts.forEachChild(fn.body, collect);
  } else rets.push(fn.body);
  return rets.some((ret) => isUnstableSelector(ts, ret, locals));
}

/** 判定 AST 标识符、计算键、静态拼接或字符串/模板字面量节点是否引用原生全局钩子。 */
export function isNativeGlobalNode(ts, node) {
  if (ts.isIdentifier(node) || ts.isPrivateIdentifier(node)) {
    return NATIVE_GLOBAL_IDENT_RE.test(node.text);
  }
  if (ts.isStringLiteralLike(node)) {
    return node.text === "mesh-host-resume" || NATIVE_GLOBAL_RE.test(node.text);
  }
  if (ts.isComputedPropertyName(node)) {
    const val = evalStaticString(ts, node.expression);
    return val !== null && (val === "mesh-host-resume" || NATIVE_GLOBAL_RE.test(val));
  }
  if (ts.isElementAccessExpression(node)) {
    const val = evalStaticString(ts, node.argumentExpression);
    return val !== null && (val === "mesh-host-resume" || NATIVE_GLOBAL_RE.test(val));
  }
  if (ts.isTemplateHead(node) || ts.isTemplateMiddle(node) || ts.isTemplateTail(node)) {
    return NATIVE_GLOBAL_RE.test(node.text);
  }
  return false;
}

/** 复用 TSX/TS AST 检查禁 any 与禁 @ts-ignore / @ts-expect-error / @ts-nocheck。 */
export function checkTsDiscipline(ts, sf, content, relPath, fail) {
  let hasAny = false;
  let hasIgnore = false;
  const checkComments = (ranges) => {
    if (hasIgnore || !ranges) return;
    for (const r of ranges) {
      if (/@ts-(?:ignore|expect-error|nocheck)\b/.test(content.slice(r.pos, r.end))) {
        hasIgnore = true;
        return;
      }
    }
  };
  const visit = (node) => {
    if (hasAny && hasIgnore) return;
    if (!hasAny) {
      if (node.kind === ts.SyntaxKind.AnyKeyword) {
        hasAny = true;
      } else if (ts.isHeritageClause(node)) {
        for (const t of node.types) {
          const expr = unwrapExpr(ts, t.expression);
          if (expr && ts.isIdentifier(expr) && expr.text === "any") {
            hasAny = true;
            break;
          }
        }
      }
    }
    const children = node.getChildren(sf);
    if (children.length === 0) {
      if (!hasIgnore && node.kind !== ts.SyntaxKind.JsxText && node.getStart(sf) > node.pos) {
        checkComments(ts.getLeadingCommentRanges(content, node.pos));
        checkComments(ts.getTrailingCommentRanges(content, node.pos));
      }
      return;
    }
    for (const child of children) visit(child);
  };
  visit(sf);
  if (hasAny) fail("ts-no-any", `${relPath} 禁止使用 any 类型`);
  if (hasIgnore)
    fail("ts-no-ignore", `${relPath} 禁止使用 @ts-ignore / @ts-expect-error / @ts-nocheck`);
}

function checkLayerImport(file, { spec, typeOnly }, fail) {
  const source = file.split("/")[3];
  const cleanSpec = normalizeImportSpec(spec);
  if (!cleanSpec.startsWith(".")) {
    if (source !== "bridge" && cleanSpec.startsWith("@tauri-apps/"))
      fail("ui-layer", `${file} 禁止直接引用 Tauri API: ${spec}`);
    return;
  }
  const resolved = path.posix.join(path.posix.dirname(file), cleanSpec);
  if (
    !file.startsWith("clients/ui/src/protocol/") &&
    (resolved === "clients/ui/src/protocol/generated" ||
      resolved.startsWith("clients/ui/src/protocol/generated/"))
  ) {
    fail("ui-layer", `${file} 禁止绕过 protocol/index.ts 直接导入 ${spec}`);
  }
  const target = resolved.startsWith("clients/ui/src/") ? resolved.split("/")[3] : null;
  if (source === "lib" && target !== "lib" && target !== "protocol") {
    fail("ui-layer", `${file} 零状态底层 lib/ 仅允许引用 protocol 与 lib 自身，禁止引用 ${spec}`);
  } else if (source === "protocol" && target !== "protocol") {
    fail("ui-layer", `${file} 协议层仅允许引用 protocol 内部文件，禁止引用 ${spec}`);
  } else if (FORBID_LAYER_IMPORTS[source]?.includes(target)) {
    const verb =
      source === "components"
        ? "纯展示组件禁止引用"
        : source === "bridge"
          ? "桥接层禁止反向引用"
          : "状态层禁止反向引用";
    fail("ui-layer", `${file} ${verb} ${spec}`);
  } else if (
    source === "state" &&
    target === "bridge" &&
    resolved !== "clients/ui/src/bridge/interface" &&
    resolved !== "clients/ui/src/bridge/interface.ts"
  ) {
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
        fail(
          "ui-state-acyclic",
          `clients/ui/src/state/ 禁止运行时循环依赖：${stack.slice(stack.indexOf(v)).join(" -> ")} -> ${v}`,
        );
      } else if (!done.has(v)) dfs(v);
    }
    stack.pop();
    visiting.delete(u);
    done.add(u);
  };
  for (const node of [...edges.keys()].sort()) if (!done.has(node)) dfs(node);
}

function checkProtocolSync(uiSrc, fail) {
  const genDir = path.join(uiSrc, "protocol/generated");
  for (const req of [
    "Command.ts",
    "Reply.ts",
    "EventEnvelope.ts",
    "Session.ts",
    "CollabChild.ts",
    "CollabTurn.ts",
    "ExternalMcpServer.ts",
  ]) {
    if (!fs.existsSync(path.join(genDir, req)))
      fail("protocol-sync", `缺少自动生成的协议类型文件 protocol/generated/${req}`);
  }
  const genFiles = fs.readdirSync(genDir).filter((f) => f.endsWith(".ts"));
  const genSet = new Set(genFiles);
  const reachable = new Set();
  const queue = [];
  const enqueue = (text, re, strict) => {
    const clean = text.replace(/\/\*[\s\S]*?\*\/|\/\/[^\n]*/g, " ");
    for (const [, dep] of clean.matchAll(re)) {
      const file = dep.endsWith(".ts") ? dep : `${dep}.ts`;
      if (!genSet.has(file)) {
        if (strict) fail("protocol-sync", `protocol/index.ts 引用了不存在的 ${file}`);
      } else if (!reachable.has(file)) {
        reachable.add(file);
        queue.push(file);
      }
    }
  };
  enqueue(
    fs.readFileSync(path.join(uiSrc, "protocol/index.ts"), "utf8"),
    /from\s+["']\.\/generated\/([^"']+)["']/g,
    true,
  );
  while (queue.length > 0)
    enqueue(
      fs.readFileSync(path.join(genDir, queue.pop()), "utf8"),
      /from\s+["']\.\/([^"']+)["']/g,
      false,
    );
  for (const file of genFiles) {
    if (!reachable.has(file))
      fail("protocol-ghost", `protocol/generated/${file} 未被 protocol/index.ts 导出或引用`);
  }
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

  const cssInv = collectCssInventory(uiSrc, walkFiles, rel, fail);
  const tsFiles = walkFiles(uiSrc, isScriptFile);
  const stateFiles = new Set(
    tsFiles
      .map((f) => rel(f))
      .filter((r) => r.startsWith("clients/ui/src/state/"))
      .map((r) => r.slice(21)),
  );
  const stateEdges = new Map([...stateFiles].map((n) => [n, new Set()]));

  for (const file of tsFiles) {
    const r = rel(file);
    if (r.startsWith("clients/ui/src/protocol/generated/")) continue;
    const content = fs.readFileSync(file, "utf8");
    const sf = parseTs(ts, r, content);
    checkTsDiscipline(ts, sf, content, r, fail);
    const isBridgeFile = r.startsWith("clients/ui/src/bridge/");
    let hasNativeGlobal = false;

    // 除 protocol/generated/ 外，clients/ui/src/ 全部目录默认受分层边界约束。
    const stateDeps = r.startsWith("clients/ui/src/state/") ? stateEdges.get(r.slice(21)) : null;
    const cssIdents = new Map();
    const connNamespaces = new Set();
    const localObjects = new Map();
    let hasCreateObjUrl = false;
    let hasRevokeObjUrl = false;

    const collectLocalObjects = (node) => {
      if (ts.isVariableDeclaration(node) && ts.isIdentifier(node.name) && node.initializer) {
        const init = unwrapExpr(ts, node.initializer);
        if (init && (ts.isObjectLiteralExpression(init) || ts.isIdentifier(init))) {
          localObjects.set(node.name.text, init);
        }
      }
      ts.forEachChild(node, collectLocalObjects);
    };
    collectLocalObjects(sf);

    const visit = (node) => {
      if (!isBridgeFile && !hasNativeGlobal && isNativeGlobalNode(ts, node)) {
        hasNativeGlobal = true;
        fail("ui-no-native-global", `${r} 禁止绕过 bridge/interface.ts 访问原生全局钩子`);
      }
      if (ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) {
        const specNode = node.moduleSpecifier;
        if (specNode && ts.isStringLiteralLike(specNode)) {
          const spec = specNode.text;
          const cleanSpec = normalizeImportSpec(spec);
          const clause = ts.isImportDeclaration(node) ? node.importClause : node;
          const bindings = ts.isImportDeclaration(node) ? clause?.namedBindings : node.exportClause;
          const elems = bindings?.elements;
          const typeOnly = Boolean(
            clause?.isTypeOnly ||
            (!clause?.name && elems?.length > 0 && elems.every((e) => e.isTypeOnly)),
          );
          checkLayerImport(r, { spec, typeOnly }, fail);
          if (stateDeps && !typeOnly) {
            for (const cand of resolveStateCandidates(r, spec, stateFiles)) stateDeps.add(cand);
          }
          if (ts.isImportDeclaration(node) && !typeOnly && cleanSpec.endsWith(".module.css")) {
            bindCssModuleImport(file, r, spec, clause, bindings, ts, cssInv, cssIdents, fail);
          }
          if (!typeOnly && r.startsWith("clients/ui/src/views/") && isStateConnectionSpec(r, spec)) {
            if (ts.isImportDeclaration(node)) {
              if (bindings && ts.isNamespaceImport(bindings)) connNamespaces.add(bindings.name.text);
              else if (bindings && ts.isNamedImports(bindings)) {
                for (const el of bindings.elements) {
                  if (!el.isTypeOnly && (el.propertyName ?? el.name).text === "invoke") {
                    fail("ui-layer", `${r} 视图层禁止直接导入底层 invoke RPC`);
                  }
                }
              }
            } else if (!node.exportClause) {
              fail("ui-layer", `${r} 视图层禁止整体转发导出 state/connection`);
            } else if (ts.isNamedExports(node.exportClause)) {
              for (const el of node.exportClause.elements) {
                if (!el.isTypeOnly && (el.propertyName ?? el.name).text === "invoke") {
                  fail("ui-layer", `${r} 视图层禁止转发导出底层 invoke RPC`);
                }
              }
            } else if (ts.isNamespaceExport(node.exportClause)) {
              fail("ui-layer", `${r} 视图层禁止命名空间转发导出 state/connection`);
            }
          }
        }
      } else if (ts.isVariableDeclaration(node) && connNamespaces.size > 0 && node.initializer) {
        const init = unwrapExpr(ts, node.initializer);
        if (
          init &&
          ts.isIdentifier(init) &&
          connNamespaces.has(init.text) &&
          isBindingExtractingInvoke(ts, node.name)
        ) {
          fail("ui-layer", `${r} 视图层禁止解构底层 invoke RPC`);
        }
      } else if (ts.isCallExpression(node)) {
        if (node.expression.kind === ts.SyntaxKind.ImportKeyword) {
          const arg = unwrapExpr(ts, node.arguments[0]);
          if (arg && ts.isStringLiteralLike(arg)) {
            const spec = arg.text;
            checkLayerImport(r, { spec, typeOnly: false }, fail);
            if (stateDeps) {
              for (const cand of resolveStateCandidates(r, spec, stateFiles)) stateDeps.add(cand);
            }
            if (r.startsWith("clients/ui/src/views/") && isStateConnectionSpec(r, spec)) {
              fail("ui-layer", `${r} 视图层禁止动态导入 state/connection`);
            }
          } else {
            fail("ui-layer", `${r} 禁止使用动态拼接/变量 import() 绕过分层边界检查`);
          }
        }
        collectStyleSetPropertyVar(ts, unwrapExpr, node, cssInv.definedCssVars);
        if (
          isCreateElementCall(ts, node) &&
          node.arguments.length >= 2 &&
          hasStylePropInObject(ts, node.arguments[1], localObjects)
        ) {
          fail("ui-no-inline-style", `${r} 禁止经由 createElement 传入内联 style`);
        }
        if (
          ts.isIdentifier(node.expression) &&
          ZUSTAND_HOOKS.has(node.expression.text) &&
          node.arguments.length > 0
        ) {
          const fn = unwrapExpr(ts, node.arguments[0]);
          if (
            fn &&
            (ts.isArrowFunction(fn) || ts.isFunctionExpression(fn)) &&
            hasUnstableZustandReturn(ts, fn)
          ) {
            const lineNo = sf.getLineAndCharacterOfPosition(node.getStart(sf)).line + 1;
            fail(
              "zustand-stable-selector",
              `${r}:${lineNo} Zustand selector 禁止直接返回新对象/数组/集合`,
            );
          }
        }
      } else if (ts.isNewExpression(node) && isNamedOrGlobal(ts, node.expression, "WebSocket")) {
        if (!r.startsWith("clients/ui/src/bridge/"))
          fail("ui-layer", `${r} 禁止直接调用原生 WebSocket`);
      } else if (
        isJsxFile(r) &&
        ((ts.isJsxAttribute(node) && ts.isIdentifier(node.name) && node.name.text === "style") ||
          (ts.isJsxSpreadAttribute(node) && hasStylePropInObject(ts, node.expression, localObjects)))
      ) {
        fail("ui-no-inline-style", `${r} 禁止内联 style 属性，请使用 CSS Modules`);
      } else if (
        isJsxFile(r) &&
        (ts.isStringLiteral(node) ||
          ts.isNoSubstitutionTemplateLiteral(node) ||
          ts.isTemplateHead(node) ||
          ts.isTemplateMiddle(node) ||
          ts.isTemplateTail(node))
      ) {
        if (HARD_COLOR_RE.test(node.text))
          fail("ui-no-hard-color", `${r} 禁止在组件中硬编码色值`);
      } else if (ts.isPropertyAccessExpression(node) || ts.isElementAccessExpression(node)) {
        const prop = getAccessPropName(ts, node);
        if (
          prop &&
          ["log", "debug", "info"].includes(prop) &&
          isNamedOrGlobal(ts, node.expression, "console")
        ) {
          fail("ui-no-console-debug", `${r} 生产代码禁止残留 console.${prop}`);
        }
        if (prop === "createObjectURL") hasCreateObjUrl = true;
        if (prop === "revokeObjectURL") hasRevokeObjUrl = true;
        const recv = unwrapExpr(ts, node.expression);
        if (recv && ts.isIdentifier(recv)) {
          const obj = recv.text;
          if (connNamespaces.has(obj) && prop === "invoke")
            fail("ui-layer", `${r} 视图层禁止经由命名空间调用底层 invoke RPC`);
          const cssInfo = cssIdents.get(obj);
          if (cssInfo && prop !== null) {
            recordCssKey(cssInv.cssUsage, cssInfo, prop, `${obj}.${prop}`, r, fail);
          } else if (cssInfo && ts.isElementAccessExpression(node)) {
            const usage = cssInv.cssUsage.get(cssInfo.cssPath);
            if (usage) usage.dynamic = true;
          }
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(sf);

    if (hasCreateObjUrl && !hasRevokeObjUrl)
      fail("ui-object-url-revoke", `${r} 调用了 createObjectURL 但未配对调用 revokeObjectURL`);
  }

  checkStateAcyclic(stateEdges, fail);
  finalizeCssChecks(cssInv, rel, fail);

  // 测试、根 TS/JS 配置文件、Electron 主进程与双端构建脚本源码同样禁止 any / @ts-ignore
  const extraTs = [
    ...walkFiles(path.join(uiRoot, "tests"), isScriptFile),
    ...walkFiles(path.join(root, "clients/desktop/electron"), isScriptFile),
    ...walkFiles(path.join(root, "clients/desktop/scripts"), isScriptFile),
    ...walkFiles(path.join(root, "clients/mobile/scripts"), isScriptFile),
    ...fs
      .readdirSync(uiRoot, { withFileTypes: true })
      .filter((e) => e.isFile() && isScriptFile(e.name))
      .map((e) => path.join(uiRoot, e.name)),
  ];
  for (const file of extraTs) {
    const content = fs.readFileSync(file, "utf8");
    const r = rel(file);
    checkTsDiscipline(ts, parseTs(ts, r, content), content, r, fail);
  }
}
