// TypeScript AST/词法静态分析（类型纪律、Zustand selector 稳定性、JSX 样式与调用）与 CSS 递归块分析。

const UNSTABLE_ARRAY_METHODS = new Set([
  "filter",
  "map",
  "slice",
  "concat",
  "flat",
  "flatMap",
  "toSorted",
  "toReversed",
  "toSpliced",
  "with",
]);
const UNSTABLE_OBJECT_METHODS = new Set(["keys", "values", "entries", "assign", "fromEntries"]);
const UNSTABLE_ARRAY_STATICS = new Set(["from", "of"]);
const UNSTABLE_CTORS = new Set(["Map", "Set", "Array", "Object"]);
const ZUSTAND_HOOKS = new Set(["useMesh", "usePrefs", "useUpdater"]);

/** 纯词法剥离 TS/JS 注释与字符串/模板字面量，同时收集全部注释文本；保留模板插值 `${...}` 内部代码。 */
export function scanTsLexical(source) {
  let code = "";
  const comments = [];
  const tplDepths = [];
  let i = 0;
  const n = source.length;
  while (i < n) {
    const ch = source[i];
    const next = source[i + 1];
    if (ch === "/" && next === "/") {
      const nl = source.indexOf("\n", i + 2);
      const end = nl === -1 ? n : nl;
      comments.push(source.slice(i, end));
      code += " ";
      i = end;
      continue;
    }
    if (ch === "/" && next === "*") {
      const endIdx = source.indexOf("*/", i + 2);
      const end = endIdx === -1 ? n : endIdx + 2;
      const seg = source.slice(i, end);
      comments.push(seg);
      code += seg.replace(/[^\n]/g, "") || " ";
      i = end;
      continue;
    }
    if (ch === '"' || ch === "'") {
      let p = i + 1;
      while (p < n) {
        if (source[p] === "\\") p += 2;
        else if (source[p] === ch) {
          p += 1;
          break;
        } else p += 1;
      }
      code += `${ch}${ch}`;
      i = p;
      continue;
    }
    if (ch === "`") {
      code += "`";
      i += 1;
      while (i < n) {
        if (source[i] === "\\") {
          i += 2;
        } else if (source[i] === "$" && source[i + 1] === "{") {
          tplDepths.push(0);
          code += "${";
          i += 2;
          break;
        } else if (source[i] === "`") {
          code += "`";
          i += 1;
          break;
        } else {
          if (source[i] === "\n") code += "\n";
          i += 1;
        }
      }
      continue;
    }
    if (tplDepths.length > 0) {
      if (ch === "{") tplDepths[tplDepths.length - 1] += 1;
      else if (ch === "}") {
        if (tplDepths[tplDepths.length - 1] === 0) {
          tplDepths.pop();
          code += "}";
          i += 1;
          while (i < n) {
            if (source[i] === "\\") i += 2;
            else if (source[i] === "$" && source[i + 1] === "{") {
              tplDepths.push(0);
              code += "${";
              i += 2;
              break;
            } else if (source[i] === "`") {
              code += "`";
              i += 1;
              break;
            } else {
              if (source[i] === "\n") code += "\n";
              i += 1;
            }
          }
          continue;
        }
        tplDepths[tplDepths.length - 1] -= 1;
      }
    }
    code += ch;
    i += 1;
  }
  return { code, comments };
}

/** 校验 TypeScript 类型纪律（禁止 any 与 @ts-ignore/@ts-expect-error/@ts-nocheck），优先走 TS AST。 */
export function checkTsDiscipline(content, relPath, fail, ts = null) {
  if (ts) {
    const kind = relPath.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
    const sf = ts.createSourceFile(relPath, content, ts.ScriptTarget.Latest, true, kind);
    let hasAny = false;
    const visit = (node) => {
      if (hasAny) return;
      if (node.kind === ts.SyntaxKind.AnyKeyword) {
        hasAny = true;
        return;
      }
      // `interface X extends any` / `class C extends any` 中 heritage clause 的表达式被解析为 Identifier
      if (ts.isHeritageClause(node)) {
        for (const t of node.types) {
          if (ts.isIdentifier(t.expression) && t.expression.text === "any") {
            hasAny = true;
            return;
          }
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(sf);
    if (hasAny) fail("ts-no-any", `${relPath} 禁止使用 any 类型`);

    const seen = new Set();
    let hasTsDirective = false;
    const scanRanges = (ranges) => {
      if (!ranges || hasTsDirective) return;
      for (const r of ranges) {
        if (seen.has(r.pos)) continue;
        seen.add(r.pos);
        if (/@ts-(?:ignore|expect-error|nocheck)\b/.test(content.slice(r.pos, r.end))) {
          hasTsDirective = true;
          return;
        }
      }
    };
    const visitComments = (node) => {
      if (hasTsDirective) return;
      scanRanges(ts.getLeadingCommentRanges(content, node.pos));
      scanRanges(ts.getTrailingCommentRanges(content, node.end));
      ts.forEachChild(node, visitComments);
    };
    visitComments(sf);
    scanRanges(ts.getLeadingCommentRanges(content, sf.endOfFileToken.pos));
    if (hasTsDirective) {
      fail("ts-no-ignore", `${relPath} 禁止使用 @ts-ignore / @ts-expect-error / @ts-nocheck`);
    }
    return;
  }

  // 无 TypeScript 时的纯词法降级检查
  const { code, comments } = scanTsLexical(content);
  if (
    /\bany\b/.test(code) &&
    /:\s*\(*\s*any\b|\bas\s+\(*\s*any\b|\bsatisfies\s+\(*\s*any\b|\bextends\s+\(*\s*any\b|<[^>]*\bany\b[^>]*>|=>\s*\(*\s*any\b|\btype\s+\w+\s*=\s*\(*\s*any\b/.test(
      code,
    )
  ) {
    fail("ts-no-any", `${relPath} 禁止使用 any 类型`);
  }
  if (comments.some((c) => /@ts-(?:ignore|expect-error|nocheck)\b/.test(c))) {
    fail("ts-no-ignore", `${relPath} 禁止使用 @ts-ignore / @ts-expect-error / @ts-nocheck`);
  }
}

function unwrapTsExpr(ts, expr) {
  let cur = expr;
  while (
    cur &&
    (ts.isParenthesizedExpression(cur) ||
      ts.isAsExpression(cur) ||
      ts.isSatisfiesExpression(cur) ||
      ts.isNonNullExpression(cur) ||
      ts.isTypeAssertionExpression(cur))
  ) {
    cur = cur.expression;
  }
  return cur;
}

function isPrimitiveLiteral(ts, node) {
  const expr = unwrapTsExpr(ts, node);
  if (!expr) return false;
  if (
    ts.isNumericLiteral(expr) ||
    ts.isStringLiteral(expr) ||
    ts.isNoSubstitutionTemplateLiteral(expr) ||
    ts.isBigIntLiteral(expr) ||
    expr.kind === ts.SyntaxKind.TrueKeyword ||
    expr.kind === ts.SyntaxKind.FalseKeyword ||
    expr.kind === ts.SyntaxKind.NullKeyword ||
    (ts.isIdentifier(expr) && expr.text === "undefined")
  ) {
    return true;
  }
  if (
    ts.isPrefixUnaryExpression(expr) &&
    (expr.operator === ts.SyntaxKind.MinusToken || expr.operator === ts.SyntaxKind.PlusToken) &&
    ts.isNumericLiteral(expr.operand)
  ) {
    return true;
  }
  return false;
}

function isUnstableSelectorExpr(ts, node, locals, seen = new Set()) {
  const expr = unwrapTsExpr(ts, node);
  if (!expr) return false;
  if (ts.isIdentifier(expr) && locals.has(expr.text) && !seen.has(expr.text)) {
    const nextSeen = new Set(seen);
    nextSeen.add(expr.text);
    return isUnstableSelectorExpr(ts, locals.get(expr.text), locals, nextSeen);
  }
  if (ts.isObjectLiteralExpression(expr) || ts.isArrayLiteralExpression(expr)) return true;
  if (
    ts.isNewExpression(expr) &&
    ts.isIdentifier(expr.expression) &&
    UNSTABLE_CTORS.has(expr.expression.text)
  ) {
    return true;
  }
  if (ts.isConditionalExpression(expr)) {
    return (
      isUnstableSelectorExpr(ts, expr.whenTrue, locals, seen) ||
      isUnstableSelectorExpr(ts, expr.whenFalse, locals, seen)
    );
  }
  if (ts.isBinaryExpression(expr)) {
    const op = expr.operatorToken.kind;
    if (
      op === ts.SyntaxKind.QuestionQuestionToken ||
      op === ts.SyntaxKind.BarBarToken ||
      op === ts.SyntaxKind.AmpersandAmpersandToken
    ) {
      return (
        isUnstableSelectorExpr(ts, expr.left, locals, seen) ||
        isUnstableSelectorExpr(ts, expr.right, locals, seen)
      );
    }
  }
  if (ts.isCallExpression(expr) && ts.isPropertyAccessExpression(expr.expression)) {
    const method = expr.expression.name.text;
    const recv = unwrapTsExpr(ts, expr.expression.expression);
    if (UNSTABLE_ARRAY_METHODS.has(method)) return true;
    if (method === "reduce" || method === "reduceRight") {
      // 允许标量累加（如 reduce((n, x) => n + 1, 0)），拦截无初始值或非标量初始值
      return expr.arguments.length < 2 || !isPrimitiveLiteral(ts, expr.arguments[1]);
    }
    if (ts.isIdentifier(recv) && recv.text === "Object" && UNSTABLE_OBJECT_METHODS.has(method)) {
      return true;
    }
    if (ts.isIdentifier(recv) && recv.text === "Array" && UNSTABLE_ARRAY_STATICS.has(method)) {
      return true;
    }
  }
  return false;
}

/** AST 检查 Zustand selector 最外层返回表达式，拦截返回新数组/新对象/新集合，防止 React 19 无限重渲染。 */
export function checkZustandSelectors(content, relPath, fail, ts = null) {
  if (!/\b(?:useMesh|usePrefs|useUpdater)\s*\(/.test(content)) return;
  if (ts) {
    const kind = relPath.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
    const sf = ts.createSourceFile(relPath, content, ts.ScriptTarget.Latest, true, kind);
    const visit = (node) => {
      if (
        ts.isCallExpression(node) &&
        ts.isIdentifier(node.expression) &&
        ZUSTAND_HOOKS.has(node.expression.text) &&
        node.arguments.length > 0
      ) {
        const fn = unwrapTsExpr(ts, node.arguments[0]);
        if (fn && (ts.isArrowFunction(fn) || ts.isFunctionExpression(fn))) {
          const locals = new Map();
          const returns = [];
          if (ts.isBlock(fn.body)) {
            const collect = (st) => {
              if (
                ts.isArrowFunction(st) ||
                ts.isFunctionExpression(st) ||
                ts.isFunctionDeclaration(st) ||
                ts.isMethodDeclaration(st) ||
                ts.isClassExpression(st) ||
                ts.isClassDeclaration(st)
              ) {
                return;
              }
              if (ts.isVariableDeclaration(st) && ts.isIdentifier(st.name) && st.initializer) {
                locals.set(st.name.text, st.initializer);
              } else if (ts.isReturnStatement(st) && st.expression) {
                returns.push(st.expression);
              }
              ts.forEachChild(st, collect);
            };
            ts.forEachChild(fn.body, collect);
          } else {
            returns.push(fn.body);
          }
          if (returns.some((ret) => isUnstableSelectorExpr(ts, ret, locals))) {
            const lineNo = sf.getLineAndCharacterOfPosition(node.getStart(sf)).line + 1;
            fail(
              "zustand-stable-selector",
              `${relPath}:${lineNo} Zustand selector 禁止直接返回新对象/新数组/新集合，请改用 useMemo 或静态常量`,
            );
          }
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(sf);
    return;
  }

  // 无 TS 时的降级检查
  const { code } = scanTsLexical(content);
  const callRe = /\b(?:useMesh|usePrefs|useUpdater)\s*\(/g;
  let match;
  while ((match = callRe.exec(code)) !== null) {
    let i = match.index + match[0].length;
    let depth = 1;
    while (i < code.length && depth > 0) {
      if (code[i] === "(") depth += 1;
      else if (code[i] === ")") depth -= 1;
      i += 1;
    }
    if (depth !== 0) continue;
    const arg = code.slice(match.index + match[0].length, i - 1).trim();
    const arrowIdx = arg.indexOf("=>");
    if (arrowIdx === -1) continue;
    const body = arg.slice(arrowIdx + 2).trim();
    const lineNo = code.slice(0, match.index).split("\n").length;
    if (
      /^\(\s*\{|^\[|\?\?\s*(?:\[\s*\]|\{\s*\})|\bnew\s+(?:Map|Set)\s*\(|\bArray\.from\s*\(/.test(
        body,
      )
    ) {
      fail(
        "zustand-stable-selector",
        `${relPath}:${lineNo} Zustand selector 禁止直接返回新对象/新数组/新集合，请改用 useMemo 或静态常量`,
      );
    }
  }
}

/** 检测 TSX 中任意 `style={...}` 或 `style="..."` 内联样式属性（AST 优先，避免注释/字符串误报）。 */
export function hasInlineStyleAttr(content, relPath, ts = null) {
  if (ts) {
    const sf = ts.createSourceFile(relPath, content, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
    let found = false;
    const visit = (node) => {
      if (found) return;
      if (ts.isJsxAttribute(node) && ts.isIdentifier(node.name) && node.name.text === "style") {
        found = true;
        return;
      }
      ts.forEachChild(node, visit);
    };
    visit(sf);
    return found;
  }
  const { code } = scanTsLexical(content);
  return /\bstyle\s*=\s*\{/.test(code);
}

/** 提取 `.module.css` 导入绑定名与路径（同时支持默认导入与 `import * as styles`）。 */
export function extractCssModuleImports(content, relPath, ts = null) {
  const results = [];
  if (ts) {
    const kind = relPath.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
    const sf = ts.createSourceFile(relPath, content, ts.ScriptTarget.Latest, false, kind);
    for (const stmt of sf.statements) {
      if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      const spec = stmt.moduleSpecifier.text;
      if (!spec.endsWith(".module.css")) continue;
      const clause = stmt.importClause;
      if (!clause || clause.isTypeOnly) continue;
      if (clause.name) results.push({ ident: clause.name.text, spec });
      if (clause.namedBindings && ts.isNamespaceImport(clause.namedBindings)) {
        results.push({ ident: clause.namedBindings.name.text, spec });
      }
    }
    return results;
  }
  const { code } = scanTsLexical(content);
  for (const [, ident, spec] of code.matchAll(
    /\bimport\s+(?:\*\s+as\s+)?([A-Za-z_$][\w$]*)\s+from\s+["']([^"']+\.module\.css)["']/g,
  )) {
    results.push({ ident, spec });
  }
  return results;
}

/** 校验视图层是否绕过 state 操作函数直接导入或经命名空间调用 state/connection 的 invoke RPC。 */
export function checkViewsNoDirectInvoke(content, relPath, fail, ts = null) {
  const { code } = scanTsLexical(content);
  if (!/state\/connection/.test(content)) return;
  const namespaces = new Set();
  let importsInvoke = false;
  if (ts) {
    const kind = relPath.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
    const sf = ts.createSourceFile(relPath, content, ts.ScriptTarget.Latest, false, kind);
    for (const stmt of sf.statements) {
      if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      if (!stmt.moduleSpecifier.text.endsWith("/state/connection")) continue;
      const clause = stmt.importClause;
      if (!clause || clause.isTypeOnly) continue;
      const bindings = clause.namedBindings;
      if (!bindings) continue;
      if (ts.isNamespaceImport(bindings)) {
        namespaces.add(bindings.name.text);
      } else if (ts.isNamedImports(bindings)) {
        for (const el of bindings.elements) {
          if (el.isTypeOnly) continue;
          const imported = (el.propertyName ?? el.name).text;
          if (imported === "invoke") importsInvoke = true;
        }
      }
    }
  } else {
    if (/\bimport\s*\{[^}]*\binvoke\b[^}]*\}\s*from\s*["'][^"']*\/state\/connection["']/.test(code)) {
      importsInvoke = true;
    }
    for (const [, ns] of code.matchAll(
      /\bimport\s*\*\s*as\s+([A-Za-z_$][\w$]*)\s+from\s+["'][^"']*\/state\/connection["']/g,
    )) {
      namespaces.add(ns);
    }
  }
  if (importsInvoke) {
    fail("ui-layer", `${relPath} 视图层禁止直接导入底层 invoke RPC，请归口到 state/ 操作函数`);
    return;
  }
  for (const ns of namespaces) {
    const propInvoke = new RegExp(
      `\\b${ns}\\s*(?:\\.\\s*invoke\\b|\\[\\s*["']invoke["']\\s*\\])|\\{[^}]*\\binvoke\\b[^}]*\\}\\s*=\\s*${ns}\\b`,
    );
    if (propInvoke.test(code)) {
      fail("ui-layer", `${relPath} 视图层禁止通过 ${ns} 直接调用底层 invoke RPC，请归口到 state/ 操作函数`);
    }
  }
}
