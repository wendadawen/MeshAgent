// Rust 词法剥离、#[cfg(...test...)] 精确区间解析与 server 跨层路径分析。

/** 剥离 Rust 注释（支持嵌套块注释）；`maskStrings=true` 时同步遮罩字符串/原始字符串/字符字面量。 */
export function maskRustNonCode(src, maskStrings = true) {
  const out = src.split("");
  const blank = (a, b) => {
    for (let k = a; k < b; k += 1) if (out[k] !== "\n") out[k] = " ";
  };
  for (let i = 0, n = src.length; i < n;) {
    const c = src[i];
    const nxt = src[i + 1];
    if (c === "/" && nxt === "/") {
      const start = i;
      i += 2;
      while (i < n && src[i] !== "\n") i += 1;
      blank(start, i);
    } else if (c === "/" && nxt === "*") {
      const start = i;
      i += 2;
      let depth = 1;
      while (i < n && depth > 0) {
        if (src[i] === "/" && src[i + 1] === "*") {
          depth += 1;
          i += 2;
        } else if (src[i] === "*" && src[i + 1] === "/") {
          depth -= 1;
          i += 2;
        } else {
          i += 1;
        }
      }
      blank(start, i);
    } else if (
      (c === "r" || ((c === "b" || c === "c") && nxt === "r")) &&
      (i === 0 || !/[A-Za-z0-9_]/.test(src[i - 1]))
    ) {
      let j = c === "r" ? i + 1 : i + 2;
      let hashes = 0;
      while (j < n && src[j] === "#") {
        hashes += 1;
        j += 1;
      }
      if (j < n && src[j] === '"') {
        const start = i;
        const close = `"${"#".repeat(hashes)}`;
        const end = src.indexOf(close, j + 1);
        i = end === -1 ? n : end + close.length;
        if (maskStrings) blank(start, i);
      } else {
        i += 1;
      }
    } else if (c === '"') {
      const start = i;
      i += 1;
      while (i < n && src[i] !== '"') i += src[i] === "\\" ? 2 : 1;
      if (i < n) i += 1;
      if (maskStrings) blank(start, i);
    } else if (c === "'") {
      if (nxt === "\\") {
        let j = i + 2;
        if (j < n) {
          if (src[j] === "x") j += 3;
          else if (src[j] === "u" && src[j + 1] === "{") {
            j += 2;
            while (j < n && src[j] !== "}" && src[j] !== "'" && src[j] !== "\n") j += 1;
            if (j < n && src[j] === "}") j += 1;
          } else {
            j += 1;
          }
        }
        if (j < n && src[j] === "'") {
          j += 1;
          if (maskStrings) blank(i, j);
          i = j;
        } else {
          i += 1;
        }
      } else {
        const cp = src.codePointAt(i + 1);
        const step = cp !== undefined && cp > 0xffff ? 2 : 1;
        if (
          i + 1 + step < n &&
          src[i + 1 + step] === "'" &&
          src[i + 1] !== "\n" &&
          src[i + 1] !== "'"
        ) {
          if (maskStrings) blank(i, i + 2 + step);
          i += 2 + step;
        } else {
          i += 1;
        }
      }
    } else {
      i += 1;
    }
  }
  return out.join("");
}

export function stripRustComments(src) {
  return maskRustNonCode(src, false);
}

export function skipBalanced(code, i, open, close) {
  let depth = 1;
  i += 1;
  while (i < code.length && depth > 0) {
    if (code[i] === open) depth += 1;
    else if (code[i] === close) depth -= 1;
    i += 1;
  }
  return i;
}

/** 三值逻辑判定 `#[cfg(...)]` 在 `test = false` 时是否恒假（严格仅测试生效）。 */
function isTestOnlyCfg(expr) {
  let i = 0;
  const skipWs = () => {
    while (i < expr.length && /\s/.test(expr[i])) i += 1;
  };
  const skipToDelim = () => {
    let depth = 0;
    while (i < expr.length) {
      const ch = expr[i];
      if (ch === '"') {
        i += 1;
        while (i < expr.length && expr[i] !== '"') i += expr[i] === "\\" ? 2 : 1;
        if (i < expr.length) i += 1;
      } else if (ch === "(") {
        depth += 1;
        i += 1;
      } else if (ch === ")") {
        if (depth === 0) break;
        depth -= 1;
        i += 1;
      } else if (ch === "," && depth === 0) {
        break;
      } else {
        i += 1;
      }
    }
  };
  const parseExpr = () => {
    skipWs();
    const start = i;
    while (i < expr.length && /[A-Za-z0-9_]/.test(expr[i])) i += 1;
    const ident = expr.slice(start, i);
    skipWs();
    if (ident.length > 0 && expr[i] === "(") {
      i += 1;
      const args = [];
      skipWs();
      while (i < expr.length && expr[i] !== ")") {
        const prev = i;
        args.push(parseExpr());
        skipWs();
        if (expr[i] === ",") {
          i += 1;
          skipWs();
        } else if (i === prev) {
          i += 1;
        }
      }
      if (expr[i] === ")") i += 1;
      if (ident === "not") return args[0] === "T" ? "F" : args[0] === "F" ? "T" : "U";
      if (ident === "all")
        return args.includes("F") ? "F" : args.every((v) => v === "T") ? "T" : "U";
      if (ident === "any")
        return args.includes("T") ? "T" : args.every((v) => v === "F") ? "F" : "U";
      return "U";
    }
    if (ident.length > 0 && expr[i] === "=") {
      i += 1;
      skipWs();
      if (expr[i] === '"') {
        i += 1;
        while (i < expr.length && expr[i] !== '"') i += expr[i] === "\\" ? 2 : 1;
        if (i < expr.length) i += 1;
      } else {
        skipToDelim();
      }
      return "U";
    }
    if (ident.length === 0 || (i < expr.length && expr[i] !== "," && expr[i] !== ")")) {
      skipToDelim();
      return "U";
    }
    return ident === "test" ? "F" : "U";
  };
  return parseExpr() === "F";
}

/** 判定 `#[cfg(...)]` 后紧跟项的终止形态：分号项、声明项或普通项。 */
function classifyCfgItem(code, pos) {
  const n = code.length;
  const skipWs = (k) => {
    while (k < n && /\s/.test(code[k])) k += 1;
    return k;
  };
  const readWord = (k) => {
    const start = k;
    while (k < n && /[A-Za-z0-9_]/.test(code[k])) k += 1;
    return [code.slice(start, k), k];
  };
  let p = pos;
  let [w, next] = readWord(p);
  if (w === "pub") {
    p = skipWs(next);
    if (code[p] === "(") p = skipWs(skipBalanced(code, p, "(", ")"));
    [w, next] = readWord(p);
  }
  while (w === "default" || w === "async" || w === "unsafe") {
    p = skipWs(next);
    [w, next] = readWord(p);
  }
  if (w === "use" || w === "static" || w === "let" || w === "type") return "semi";
  if (w === "const") {
    const [afterConst] = readWord(skipWs(next));
    return afterConst === "fn" || afterConst === "unsafe" || afterConst === "extern"
      ? "decl"
      : "semi";
  }
  if (
    w === "fn" ||
    w === "struct" ||
    w === "enum" ||
    w === "trait" ||
    w === "impl" ||
    w === "mod" ||
    w === "extern"
  ) {
    return "decl";
  }
  return "other";
}

/** 用大括号配对扫描全部仅测试生效的 `#[cfg(...test...)]` 与 `#![cfg(...test...)]` 区间，保留后续生产代码。 */
export function findInlineTestRanges(src) {
  const code = maskRustNonCode(src, true);
  const ranges = [];
  const braceStack = [];
  let attrGroupStart = null;
  const n = code.length;
  const skipWs = (pos) => {
    while (pos < n && /\s/.test(code[pos])) pos += 1;
    return pos;
  };
  for (let i = 0; i < n;) {
    if (/\s/.test(code[i])) {
      i += 1;
      continue;
    }
    if (code[i] === "{") {
      braceStack.push(i);
      attrGroupStart = null;
      i += 1;
      continue;
    }
    if (code[i] === "}") {
      braceStack.pop();
      attrGroupStart = null;
      i += 1;
      continue;
    }
    if (code[i] === "#") {
      const attrStart = i;
      let j = skipWs(i + 1);
      const isInner = code[j] === "!";
      if (isInner) j = skipWs(j + 1);
      if (code[j] === "[") {
        const attrEnd = skipBalanced(code, j, "[", "]");
        const rawInner = stripRustComments(src.slice(j + 1, attrEnd - 1)).trim();
        const cfgMatch = rawInner.match(/^cfg\s*\(([\s\S]*)\)$/);
        if (isInner) {
          attrGroupStart = null;
          if (cfgMatch && isTestOnlyCfg(cfgMatch[1])) {
            if (braceStack.length === 0) return [[0, n]];
            const enclosingOpen = braceStack[braceStack.length - 1];
            const blockEnd = skipBalanced(code, enclosingOpen, "{", "}");
            ranges.push([enclosingOpen + 1, Math.max(enclosingOpen + 1, blockEnd - 1)]);
            i = Math.max(attrEnd, blockEnd - 1);
            continue;
          }
          i = attrEnd;
          continue;
        }
        if (attrGroupStart === null) attrGroupStart = attrStart;
        if (cfgMatch && isTestOnlyCfg(cfgMatch[1])) {
          const rangeStart = attrGroupStart;
          attrGroupStart = null;
          let p = skipWs(attrEnd);
          while (p < n && code[p] === "#") {
            const br = skipWs(p + 1);
            if (code[br] !== "[") break;
            p = skipWs(skipBalanced(code, br, "[", "]"));
          }
          const kind = classifyCfgItem(code, p);
          let q = p;
          let paren = 0;
          let brk = 0;
          let itemEnd = n;
          while (q < n) {
            const ch = code[q];
            if (ch === "(") paren += 1;
            else if (ch === ")") paren -= 1;
            else if (ch === "[") brk += 1;
            else if (ch === "]") brk -= 1;
            else if (paren === 0 && brk === 0) {
              if (ch === "{") {
                q = skipBalanced(code, q, "{", "}");
                if (kind === "semi") continue;
                const after = skipWs(q);
                if (/^else\b/.test(code.slice(after))) {
                  q = after + 4;
                  continue;
                }
                itemEnd = q;
                break;
              } else if (ch === ";" || (ch === "," && kind === "other")) {
                itemEnd = q + 1;
                break;
              } else if (ch === "}") {
                itemEnd = q;
                break;
              }
            }
            q += 1;
          }
          ranges.push([rangeStart, itemEnd]);
          i = itemEnd;
          continue;
        }
        i = attrEnd;
        continue;
      }
    }
    attrGroupStart = null;
    i += 1;
  }
  return ranges;
}

/** 扫描 Rust 测试切片中未经 `allow-sleep:` 豁免的裸 `sleep(` / `sleep_until(` 调用行号（遮罩注释与字符串）。 */
export function findTestSleepLines(slice, startLine = 0) {
  const rawLines = slice.split("\n");
  const codeLines = maskRustNonCode(slice, true).split("\n");
  const hits = [];
  for (let i = 0; i < codeLines.length; i += 1) {
    if (
      /\bsleep(?:_until)?\s*\(/.test(codeLines[i] ?? "") &&
      !(rawLines[i] ?? "").includes("allow-sleep:")
    ) {
      hits.push(startLine + i + 1);
    }
  }
  return hits;
}

export function stripInlineTests(src) {
  const ranges = findInlineTestRanges(src);
  if (ranges.length === 0) return src;
  const out = src.split("");
  for (const [start, end] of ranges) {
    for (let k = start; k < end; k += 1) if (out[k] !== "\n") out[k] = " ";
  }
  return out.join("");
}

export function isRustTestOnlyFile(relPath) {
  return (
    relPath.includes("/tests/") ||
    relPath.includes("/test_support/") ||
    relPath.endsWith("/tests.rs") ||
    relPath.endsWith("_tests.rs") ||
    relPath.endsWith("/test_support.rs") ||
    relPath.endsWith("_test_support.rs") ||
    relPath.endsWith("_smoke.rs")
  );
}

export function extractRustEnumVariants(src, enumName) {
  const raw = stripInlineTests(src);
  const masked = maskRustNonCode(raw, true);
  const m = masked.match(new RegExp(`\\bpub\\s+enum\\s+${enumName}(?:<[^>]*>)?\\s*\\{`));
  if (!m) return null;
  const bodyStart = m.index + m[0].length;
  const bodyEnd = skipBalanced(masked, bodyStart - 1, "{", "}") - 1;
  const maskedBody = masked.slice(bodyStart, bodyEnd);
  const rawBody = raw.slice(bodyStart, bodyEnd);
  const variants = new Set();
  let pendingRename = null;
  for (let p = 0, n = maskedBody.length; p < n;) {
    while (p < n && /[\s,]/.test(maskedBody[p])) p += 1;
    if (p >= n) break;
    if (maskedBody[p] === "#") {
      let j = p + 1;
      while (j < n && /\s/.test(maskedBody[j])) j += 1;
      if (maskedBody[j] === "[") {
        const attrEnd = skipBalanced(maskedBody, j, "[", "]");
        const maskedAttr = maskedBody.slice(j + 1, attrEnd - 1);
        const rawAttr = rawBody.slice(j + 1, attrEnd - 1);
        const serdeOpen = maskedAttr.match(/^\s*serde\s*\(/);
        if (serdeOpen) {
          const rm = maskedAttr.slice(serdeOpen[0].length).match(/(?:^|,)\s*rename\s*=/);
          if (rm) {
            const valStart = serdeOpen[0].length + rm.index + rm[0].length;
            const strMatch = stripRustComments(rawAttr.slice(valStart)).match(
              /^\s*"((?:\\.|[^"\\])*)"/,
            );
            if (strMatch) pendingRename = strMatch[1].replace(/\\(.)/g, "$1");
          }
        }
        p = attrEnd;
        continue;
      }
      p += 1;
      continue;
    }
    if (
      maskedBody[p] === "r" &&
      maskedBody[p + 1] === "#" &&
      /[A-Za-z_]/.test(maskedBody[p + 2] ?? "")
    ) {
      p += 2;
    }
    if (/[A-Za-z_]/.test(maskedBody[p])) {
      let end = p + 1;
      while (end < n && /[A-Za-z0-9_]/.test(maskedBody[end])) end += 1;
      const ident = maskedBody.slice(p, end);
      variants.add(pendingRename ?? ident.replace(/([a-z0-9])([A-Z])/g, "$1_$2").toLowerCase());
      pendingRename = null;
      p = end;
      let cur = 0;
      let brk = 0;
      while (p < n) {
        const ch = maskedBody[p];
        if (ch === "[") brk += 1;
        else if (ch === "]") brk -= 1;
        else if (ch === "{" || ch === "(") cur += 1;
        else if (ch === "}" || ch === ")") cur -= 1;
        else if (ch === "," && cur === 0 && brk === 0) {
          p += 1;
          break;
        }
        p += 1;
      }
      continue;
    }
    p += 1;
  }
  return variants;
}

function splitTopLevelCommas(body) {
  const parts = [];
  let start = 0;
  let depth = 0;
  for (let i = 0; i < body.length; i += 1) {
    const ch = body[i];
    if (ch === "{" || ch === "(" || ch === "[") depth += 1;
    else if (ch === "}" || ch === ")" || ch === "]") depth -= 1;
    else if (ch === "," && depth === 0) {
      parts.push(body.slice(start, i).trim());
      start = i + 1;
    }
  }
  parts.push(body.slice(start).trim());
  return parts.filter(Boolean);
}

function collectForbiddenPathHits(expr, remainingSupers, forbid, hits) {
  let s = expr.trim();
  let rem = remainingSupers;
  while (true) {
    if (/^self\s*::/.test(s)) s = s.replace(/^self\s*::\s*/, "");
    else if (/^super\s*::/.test(s)) {
      s = s.replace(/^super\s*::\s*/, "");
      rem -= 1;
    } else break;
  }
  if (rem < 0) return;
  if (s.startsWith("{")) {
    const end = skipBalanced(s, 0, "{", "}");
    for (const part of splitTopLevelCommas(s.slice(1, end - 1))) {
      collectForbiddenPathHits(part, rem, forbid, hits);
    }
    return;
  }
  if (rem === 0) {
    const seg = s.match(/^(?:r#)?([A-Za-z_][A-Za-z0-9_]*)/)?.[1];
    if (seg && forbid.has(seg)) hits.add(seg);
  }
}

/** 扫描 `crate::` 与任意层级 `super::` 路径（含花括号分组与内联 mod），返回越界模块名集合。 */
export function findCrossLayerImports(code, fileDepth, forbid) {
  const hits = new Set();
  const braceStack = [];
  let inlineModDepth = 0;
  let pendingModBrace = false;
  for (let i = 0, n = code.length; i < n;) {
    const ch = code[i];
    if (ch === "{") {
      braceStack.push(pendingModBrace);
      if (pendingModBrace) inlineModDepth += 1;
      pendingModBrace = false;
      i += 1;
    } else if (ch === "}") {
      if (braceStack.pop()) inlineModDepth -= 1;
      pendingModBrace = false;
      i += 1;
    } else if (/[A-Za-z_]/.test(ch)) {
      const start = i;
      while (i < n && /[A-Za-z0-9_]/.test(code[i])) i += 1;
      const word = code.slice(start, i);
      if (word === "mod" && code[start - 1] !== "#") {
        let j = i;
        while (j < n && /\s/.test(code[j])) j += 1;
        if (code[j] === "r" && code[j + 1] === "#") j += 2;
        const nameStart = j;
        while (j < n && /[A-Za-z0-9_]/.test(code[j])) j += 1;
        while (j < n && /\s/.test(code[j])) j += 1;
        if (j > nameStart && code[j] === "{") {
          pendingModBrace = true;
          i = j;
        }
      } else if (
        (word === "crate" || word === "super") &&
        !(start >= 2 && code[start - 1] === ":" && code[start - 2] === ":")
      ) {
        let j = i;
        while (j < n && /\s/.test(code[j])) j += 1;
        if (code[j] === ":" && code[j + 1] === ":") {
          let end = j + 2;
          while (end < n) {
            while (end < n && /\s/.test(code[end])) end += 1;
            if (code[end] === "{") {
              end = skipBalanced(code, end, "{", "}");
              break;
            }
            const segStart = end;
            if (
              code[end] === "r" &&
              code[end + 1] === "#" &&
              /[A-Za-z_]/.test(code[end + 2] ?? "")
            ) {
              end += 2;
            }
            while (end < n && /[A-Za-z0-9_]/.test(code[end])) end += 1;
            if (end === segStart) break;
            let next = end;
            while (next < n && /\s/.test(code[next])) next += 1;
            if (code[next] === ":" && code[next + 1] === ":") {
              end = next + 2;
              continue;
            }
            break;
          }
          const rem = word === "crate" ? 0 : fileDepth + inlineModDepth - 1;
          collectForbiddenPathHits(code.slice(j + 2, end), rem, forbid, hits);
          i = end;
        }
      }
    } else {
      i += 1;
    }
  }
  return hits;
}
