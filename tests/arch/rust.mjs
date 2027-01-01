// Rust 词法剥离与 `#[cfg(...test...)]` 精确区间解析。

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
          let angle = 0;
          let itemEnd = n;
          while (q < n) {
            const ch = code[q];
            if (ch === "(") paren += 1;
            else if (ch === ")") paren -= 1;
            else if (ch === "[") brk += 1;
            else if (ch === "]") brk -= 1;
            else if (paren === 0 && brk === 0) {
              if (kind === "decl" && (ch === "-" || ch === "=") && code[q + 1] === ">") {
                q += 2;
                continue;
              }
              if (kind === "decl" && ch === "<") {
                angle += 1;
              } else if (kind === "decl" && ch === ">") {
                if (angle > 0) angle -= 1;
              } else if (ch === "{") {
                q = skipBalanced(code, q, "{", "}");
                if (kind === "semi" || (kind === "decl" && angle > 0)) continue;
                const after = skipWs(q);
                if (/^else\b/.test(code.slice(after))) {
                  q = after + 4;
                  continue;
                }
                itemEnd = q;
                break;
              } else if (angle === 0 && (ch === ";" || (ch === "," && kind === "other"))) {
                itemEnd = q + 1;
                break;
              } else if (angle === 0 && ch === "}") {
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

function collectSleepAliases(code) {
  const aliases = new Set();
  for (const m of code.matchAll(/\buse\s+([^;]+);/g)) {
    const stmt = m[1];
    for (const am of stmt.matchAll(/\b(?:r#)?sleep(?:_until|_ms)?\s+as\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\b/g)) {
      if (am[1] !== "_") aliases.add(am[1]);
    }
  }
  return aliases;
}

function hasValidAllowSleepReason(rawLine) {
  const noStr = rawLine.replace(/"(?:\\.|[^"\\])*"/g, '""');
  return /(?:\/\/|\/\*)\s*allow-sleep:\s*[^*\s]/.test(noStr);
}

/** 扫描 Rust 测试切片中未经 `allow-sleep: <理由>` 豁免的裸 `sleep` / `sleep_until` / `sleep_ms` 及别名调用行号。 */
export function findTestSleepLines(slice, startLine = 0, unitTest = true) {
  const rawLines = slice.split("\n");
  const code = maskRustNonCode(slice, true);
  const aliases = [...collectSleepAliases(code)].map((a) => a.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  const names = ["sleep(?:_until|_ms)?", ...aliases].join("|");
  const callRe = new RegExp(`(?<!\\bfn\\s+)\\b(?:${names})\\s*\\(`, "g");
  const hits = new Set();
  // 集成测试可轮询外部进程，单测的周期性写入和限速必须使用虚拟时钟。
  if (unitTest) {
    const paused = [];
    const attr = /#\s*\[\s*tokio::test\s*\([^)]*\bstart_paused\s*=\s*true\b[^)]*\)\s*\][^{]*\{/g;
    for (const m of code.matchAll(attr)) {
      paused.push([m.index, skipBalanced(code, m.index + m[0].length - 1, "{", "}")]);
    }
    for (const m of code.matchAll(/(?<!\bfn\s+)\binterval(?:_at)?\s*\(/g)) {
      if (!paused.some(([start, end]) => start <= m.index && m.index < end)) {
        hits.add(startLine + code.slice(0, m.index).split("\n").length);
      }
    }
  }
  for (const m of code.matchAll(callRe)) {
    const lineIdx = code.slice(0, m.index).split("\n").length - 1;
    if (!hasValidAllowSleepReason(rawLines[lineIdx] ?? "")) {
      hits.add(startLine + lineIdx + 1);
    }
  }
  return [...hits].sort((a, b) => a - b);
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

export {
  findCrossLayerImports,
  findCrossLayerPathAttrs,
  hasForbiddenSqlx,
} from "./rustLayer.mjs";
