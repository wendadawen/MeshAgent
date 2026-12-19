// TypeScript AST/词法静态分析（类型纪律、Zustand selector 稳定性、JSX 样式与调用）。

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

function maskRangePreservingNewlines(chars, start, end) {
  for (let i = start; i < end; i += 1) {
    if (chars[i] !== "\n" && chars[i] !== "\r") chars[i] = " ";
  }
}

/**
 * 扫描 TS/JS 源码：有 TypeScript 时先用 AST 精准掩码字符串/正则/模板文本/JSX 文本，
 * 再用官方 `ts.createScanner` 一次性收集全部注释（含空块内注释与正则后注释）；
 * 无 TypeScript 时退回轻量词法扫描，同时保留 `noComments`（含字符串原文）避免误报。
 */
export function scanTsSource(source, relPath = "file.ts", ts = null) {
  if (ts) {
    const isTsx = relPath.endsWith(".tsx");
    const kind = isTsx ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
    const variant = isTsx ? ts.LanguageVariant.JSX : ts.LanguageVariant.Standard;
    const sf = ts.createSourceFile(relPath, source, ts.ScriptTarget.Latest, true, kind);
    const literalChars = source.split("");
    const visitLiterals = (node) => {
      if (ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node)) {
        maskRangePreservingNewlines(literalChars, node.getStart(sf) + 1, node.end - 1);
        return;
      }
      if (
        ts.isRegularExpressionLiteral(node) ||
        ts.isJsxText(node) ||
        ts.isTemplateHead(node) ||
        ts.isTemplateMiddle(node) ||
        ts.isTemplateTail(node)
      ) {
        maskRangePreservingNewlines(literalChars, node.getStart(sf), node.end);
        return;
      }
      ts.forEachChild(node, visitLiterals);
    };
    visitLiterals(sf);

    const maskedForScan = literalChars.join("");
    const scanner = ts.createScanner(ts.ScriptTarget.Latest, false, variant, maskedForScan);
    const comments = [];
    const noCommentChars = source.split("");
    const codeChars = literalChars;
    let tok = scanner.scan();
    while (tok !== ts.SyntaxKind.EndOfFileToken) {
      if (
        tok === ts.SyntaxKind.SingleLineCommentTrivia ||
        tok === ts.SyntaxKind.MultiLineCommentTrivia
      ) {
        const start = scanner.getTokenStart();
        const end = scanner.getTextPos();
        comments.push(source.slice(start, end));
        maskRangePreservingNewlines(noCommentChars, start, end);
        maskRangePreservingNewlines(codeChars, start, end);
      }
      tok = scanner.scan();
    }
    return { code: codeChars.join(""), noComments: noCommentChars.join(""), comments };
  }

  return scanTsFallback(source);
}

/** 纯 Node 降级词法扫描：同时产出剥注释+字符串（code）与仅剥注释（noComments）。 */
function scanTsFallback(source) {
  let code = "";
  let noComments = "";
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
      noComments += " ";
      i = end;
      continue;
    }
    if (ch === "/" && next === "*") {
      const endIdx = source.indexOf("*/", i + 2);
      const end = endIdx === -1 ? n : endIdx + 2;
      const seg = source.slice(i, end);
      comments.push(seg);
      const blank = seg.replace(/[^\n]/g, "") || " ";
      code += blank;
      noComments += blank;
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
      noComments += source.slice(i, p);
      i = p;
      continue;
    }
    if (ch === "`") {
      code += "`";
      noComments += "`";
      i += 1;
      while (i < n) {
        if (source[i] === "\\") {
          noComments += source.slice(i, i + 2);
          i += 2;
        } else if (source[i] === "$" && source[i + 1] === "{") {
          tplDepths.push(0);
          code += "${";
          noComments += "${";
          i += 2;
          break;
        } else if (source[i] === "`") {
          code += "`";
          noComments += "`";
          i += 1;
          break;
        } else {
          if (source[i] === "\n") code += "\n";
          noComments += source[i];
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
          noComments += "}";
          i += 1;
          while (i < n) {
            if (source[i] === "\\") {
              noComments += source.slice(i, i + 2);
              i += 2;
            } else if (source[i] === "$" && source[i + 1] === "{") {
              tplDepths.push(0);
              code += "${";
              noComments += "${";
              i += 2;
              break;
            } else if (source[i] === "`") {
              code += "`";
              noComments += "`";
              i += 1;
              break;
            } else {
              if (source[i] === "\n") code += "\n";
              noComments += source[i];
              i += 1;
            }
          }
          continue;
        }
        tplDepths[tplDepths.length - 1] -= 1;
      }
    }
    code += ch;
    noComments += ch;
    i += 1;
  }
  return { code, noComments, comments };
}

/** 校验 TypeScript 类型纪律（禁止 any 与 @ts-ignore/@ts-expect-error/@ts-nocheck），优先走 TS AST + Scanner。 */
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
      // `interface X extends any` / `class C extends any` 中 heritage clause 表达式被解析为 Identifier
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

    const { comments } = scanTsSource(content, relPath, ts);
    if (comments.some((c) => /@ts-(?:ignore|expect-error|nocheck)\b/.test(c))) {
      fail("ts-no-ignore", `${relPath} 禁止使用 @ts-ignore / @ts-expect-error / @ts-nocheck`);
    }
    return;
  }

  // 无 TypeScript 时的纯词法降级检查
  const { code, comments } = scanTsFallback(content);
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
  const { code } = scanTsFallback(content);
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
  const { code } = scanTsFallback(content);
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
  const { noComments } = scanTsFallback(content);
  for (const [, ident, spec] of noComments.matchAll(
    /\bimport\s+(?:\*\s+as\s+)?([A-Za-z_$][\w$]*)\s+from\s+["']([^"']+\.module\.css)["']/g,
  )) {
    results.push({ ident, spec });
  }
  return results;
}

function escapeRegExp(s) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function isConnectionModuleSpec(spec) {
  return spec.endsWith("/state/connection") || spec.endsWith("/state/connection.ts");
}

/** 校验视图层是否绕过 state 操作函数直接导入或经命名空间调用 state/connection 的 invoke RPC。 */
export function checkViewsNoDirectInvoke(content, relPath, fail, ts = null) {
  if (!/state\/connection/.test(content)) return;
  if (ts) {
    const kind = relPath.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS;
    const sf = ts.createSourceFile(relPath, content, ts.ScriptTarget.Latest, true, kind);
    const namespaces = new Set();
    let importsInvoke = false;
    for (const stmt of sf.statements) {
      if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      if (!isConnectionModuleSpec(stmt.moduleSpecifier.text)) continue;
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
    if (importsInvoke) {
      fail("ui-layer", `${relPath} 视图层禁止直接导入底层 invoke RPC，请归口到 state/ 操作函数`);
      return;
    }
    if (namespaces.size === 0) return;
    let violatedNs = null;
    const isNsIdent = (expr) => {
      const target = unwrapTsExpr(ts, expr);
      return target && ts.isIdentifier(target) && namespaces.has(target.text) ? target.text : null;
    };
    const isInvokeKey = (node) =>
      (ts.isIdentifier(node) && node.text === "invoke") ||
      ((ts.isStringLiteral(node) || ts.isNoSubstitutionTemplateLiteral(node)) &&
        node.text === "invoke");
    const visit = (node) => {
      if (violatedNs) return;
      if (ts.isPropertyAccessExpression(node) && node.name.text === "invoke") {
        violatedNs = isNsIdent(node.expression);
        if (violatedNs) return;
      } else if (ts.isElementAccessExpression(node)) {
        const arg = unwrapTsExpr(ts, node.argumentExpression);
        if (arg && isInvokeKey(arg)) {
          violatedNs = isNsIdent(node.expression);
          if (violatedNs) return;
        }
      } else if (
        ts.isVariableDeclaration(node) &&
        ts.isObjectBindingPattern(node.name) &&
        node.initializer
      ) {
        const ns = isNsIdent(node.initializer);
        if (ns) {
          for (const el of node.name.elements) {
            if (isInvokeKey(el.propertyName ?? el.name)) {
              violatedNs = ns;
              return;
            }
          }
        }
      } else if (
        ts.isBinaryExpression(node) &&
        node.operatorToken.kind === ts.SyntaxKind.EqualsToken &&
        ts.isObjectLiteralExpression(node.left)
      ) {
        const ns = isNsIdent(node.right);
        if (ns) {
          for (const prop of node.left.properties) {
            if (
              (ts.isShorthandPropertyAssignment(prop) || ts.isPropertyAssignment(prop)) &&
              isInvokeKey(prop.name)
            ) {
              violatedNs = ns;
              return;
            }
          }
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(sf);
    if (violatedNs) {
      fail(
        "ui-layer",
        `${relPath} 视图层禁止通过 ${violatedNs} 直接调用底层 invoke RPC，请归口到 state/ 操作函数`,
      );
    }
    return;
  }

  const { noComments } = scanTsFallback(content);
  if (
    /\bimport\s*\{[^}]*\binvoke\b[^}]*\}\s*from\s*["'][^"']*\/state\/connection(?:\.ts)?["']/.test(
      noComments,
    )
  ) {
    fail("ui-layer", `${relPath} 视图层禁止直接导入底层 invoke RPC，请归口到 state/ 操作函数`);
    return;
  }
  for (const [, ns] of noComments.matchAll(
    /\bimport\s*\*\s*as\s+([A-Za-z_$][\w$]*)\s+from\s+["'][^"']*\/state\/connection(?:\.ts)?["']/g,
  )) {
    const escaped = escapeRegExp(ns);
    const propInvoke = new RegExp(
      `(?<![\\w$])${escaped}\\s*(?:\\.\\s*invoke\\b|\\[\\s*["'\`]invoke["'\`]\\s*\\])|\\{[^}]*\\binvoke\\b[^}]*\\}\\s*=\\s*${escaped}(?![\\w$])`,
    );
    if (propInvoke.test(noComments)) {
      fail("ui-layer", `${relPath} 视图层禁止通过 ${ns} 直接调用底层 invoke RPC，请归口到 state/ 操作函数`);
    }
  }
}
