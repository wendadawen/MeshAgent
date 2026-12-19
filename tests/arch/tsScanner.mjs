// TypeScript / JavaScript 源码词法扫描器（优先用 TS AST 掩码字面量与正则，无 TS 时退回纯 Node 词法）。

function maskRangePreservingNewlines(chars, start, end, keepLineContinuations = false) {
  for (let i = start; i < end; i += 1) {
    const ch = chars[i];
    if (ch === "\n" || ch === "\r" || ch === "\u2028" || ch === "\u2029") continue;
    if (
      keepLineContinuations &&
      ch === "\\" &&
      i + 1 < end &&
      (chars[i + 1] === "\n" ||
        chars[i + 1] === "\r" ||
        chars[i + 1] === "\u2028" ||
        chars[i + 1] === "\u2029")
    ) {
      continue;
    }
    chars[i] = " ";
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
        maskRangePreservingNewlines(
          literalChars,
          node.getStart(sf) + 1,
          node.end - 1,
          ts.isStringLiteral(node),
        );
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
export function scanTsFallback(source) {
  let code = "";
  let noComments = "";
  const comments = [];
  const tplDepths = [];
  let i = 0;
  const n = source.length;
  const scanTemplateBody = () => {
    while (i < n) {
      if (source[i] === "\\") {
        if (source[i + 1] === "\r" && source[i + 2] === "\n") {
          code += "\r\n";
          noComments += source.slice(i, i + 3);
          i += 3;
        } else {
          if (source[i + 1] === "\n" || source[i + 1] === "\r") code += source[i + 1];
          noComments += source.slice(i, i + 2);
          i += 2;
        }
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
  };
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
      let newlines = "";
      while (p < n) {
        if (source[p] === "\\") {
          if (source[p + 1] === "\r" && source[p + 2] === "\n") {
            newlines += "\r\n";
            p += 3;
          } else {
            if (source[p + 1] === "\n" || source[p + 1] === "\r") newlines += source[p + 1];
            p += 2;
          }
        } else if (source[p] === ch) {
          p += 1;
          break;
        } else {
          if (source[p] === "\n" || source[p] === "\r") newlines += source[p];
          p += 1;
        }
      }
      code += `${ch}${newlines}${ch}`;
      noComments += source.slice(i, p);
      i = p;
      continue;
    }
    if (ch === "`") {
      code += "`";
      noComments += "`";
      i += 1;
      scanTemplateBody();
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
          scanTemplateBody();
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
