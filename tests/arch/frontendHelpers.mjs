// 前端架构守卫辅助函数：脚本后缀判定、路径归一化、静态字符串折叠与 style/createElement/invoke 检测。

import path from "node:path";

export const SCRIPT_EXT_RE = /\.[cm]?[jt]sx?$/i;
export const SCRIPT_EXTS = [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];
export const HARD_COLOR_RE =
  /#[0-9a-fA-F]{3,8}\b|\b(?:rgba?|hsla?|oklch|oklab|hwb|lab|lch|color)\s*\(/i;

export const isScriptFile = (filePath) => SCRIPT_EXT_RE.test(filePath);
export const isJsxFile = (filePath) => /\.[jt]sx$/i.test(filePath);
export const normalizeImportSpec = (spec) => spec.split(/[?#]/, 1)[0];

export function unwrapExpr(ts, expr) {
  while (
    expr &&
    (ts.isParenthesizedExpression(expr) ||
      ts.isAsExpression(expr) ||
      ts.isSatisfiesExpression(expr) ||
      ts.isNonNullExpression(expr) ||
      ts.isTypeAssertionExpression(expr))
  ) {
    expr = expr.expression;
  }
  return expr;
}

/** 折叠字面量与纯字符串拼接（例如 `"__TAURI" + "_METADATA__"`），用于拦截计算键绕过。 */
export function evalStaticString(ts, node) {
  const e = unwrapExpr(ts, node);
  if (!e) return null;
  if (ts.isStringLiteralLike(e)) return e.text;
  if (ts.isBinaryExpression(e) && e.operatorToken.kind === ts.SyntaxKind.PlusToken) {
    const left = evalStaticString(ts, e.left);
    const right = evalStaticString(ts, e.right);
    if (left !== null && right !== null) return left + right;
  }
  return null;
}

export function getAccessPropName(ts, node) {
  if (ts.isPropertyAccessExpression(node)) return node.name.text;
  if (ts.isElementAccessExpression(node)) return evalStaticString(ts, node.argumentExpression);
  return null;
}

/** 判定某导入路径相对 `fromRel` 是否指向 `clients/ui/src/state/connection`（含 `/index.*` 与 `?query`）。 */
export function isStateConnectionSpec(fromRel, rawSpec) {
  const clean = normalizeImportSpec(rawSpec);
  if (!clean.startsWith(".")) return false;
  const resolved = path.posix.join(path.posix.dirname(fromRel), clean);
  if (resolved === "clients/ui/src/state/connection") return true;
  if (!resolved.startsWith("clients/ui/src/state/connection")) return false;
  const suffix = resolved.slice("clients/ui/src/state/connection".length);
  return (
    SCRIPT_EXTS.includes(suffix) ||
    suffix === "/index" ||
    SCRIPT_EXTS.some((ext) => suffix === `/index${ext}`)
  );
}

/** 将 `state/` 内相对导入解析为依赖图节点（覆盖全部脚本后缀与 `index.tsx`）。 */
export function resolveStateCandidates(fromRel, rawSpec, stateFiles) {
  const clean = normalizeImportSpec(rawSpec);
  if (!clean.startsWith(".")) return [];
  const resolved = path.posix
    .join(path.posix.dirname(fromRel), clean)
    .replace(/^clients\/ui\/src\/state\//, "");
  const cands = [resolved];
  for (const ext of SCRIPT_EXTS) cands.push(`${resolved}${ext}`);
  cands.push(`${resolved}/index`);
  for (const ext of SCRIPT_EXTS) cands.push(`${resolved}/index${ext}`);
  return cands.filter((c) => stateFiles.has(c));
}

export function hasStylePropInObject(ts, expr, localObjects = new Map(), seen = new Set()) {
  const obj = unwrapExpr(ts, expr);
  if (!obj) return false;
  if (ts.isIdentifier(obj) && localObjects.has(obj.text) && !seen.has(obj.text)) {
    const nextSeen = new Set(seen);
    nextSeen.add(obj.text);
    return hasStylePropInObject(ts, localObjects.get(obj.text), localObjects, nextSeen);
  }
  if (!ts.isObjectLiteralExpression(obj)) return false;
  return obj.properties.some((prop) => {
    if (ts.isSpreadAssignment(prop)) {
      return hasStylePropInObject(ts, prop.expression, localObjects, seen);
    }
    if (!ts.isPropertyAssignment(prop) && !ts.isShorthandPropertyAssignment(prop)) return false;
    const name = prop.name;
    if (ts.isIdentifier(name) || ts.isStringLiteralLike(name)) return name.text === "style";
    if (ts.isComputedPropertyName(name)) return evalStaticString(ts, name.expression) === "style";
    return false;
  });
}

export function isCreateElementCall(ts, callExpr) {
  const callee = unwrapExpr(ts, callExpr.expression);
  if (!callee) return false;
  if (ts.isIdentifier(callee)) {
    return (
      callee.text === "createElement" ||
      callee.text === "jsx" ||
      callee.text === "jsxs" ||
      callee.text === "jsxDEV"
    );
  }
  if (ts.isPropertyAccessExpression(callee) || ts.isElementAccessExpression(callee)) {
    return getAccessPropName(ts, callee) === "createElement";
  }
  return false;
}

export function isBindingExtractingInvoke(ts, node) {
  if (!ts.isObjectBindingPattern(node)) return false;
  return node.elements.some((el) => {
    const prop = el.propertyName ?? el.name;
    if (ts.isIdentifier(prop) || ts.isStringLiteralLike(prop)) return prop.text === "invoke";
    if (ts.isComputedPropertyName(prop)) return evalStaticString(ts, prop.expression) === "invoke";
    return false;
  });
}
