// Markdown/数学公式边界治理：L0 围栏与控制令牌净化、L1 定界符规范化（O(N)）、L2 AST 安全校验。

import {
  advanceBlockFence,
  countRun,
  findParagraphEnd,
  inspectContainerLine,
  openBlockFence,
  scanInlineCodeSpan,
  stripBlockquotePrefix,
  TRAILING_HSPACE_RE,
  type BlockFence,
} from "./markdownFences";

export {
  advanceBlockFence,
  inspectContainerLine,
  openBlockFence,
  scanInlineCodeSpan,
  stripBlockquotePrefix,
  type BlockFence,
};

interface MdastNode {
  type: string;
  value?: string;
  position?: { start?: { offset?: number }; end?: { offset?: number } };
  children?: MdastNode[];
}

const CJK_RE = /[\u4e00-\u9fff]/;
const LATEX_CMD_RE = /\\[A-Za-z]+/;
const TEMPLATE_VAR_RE = /^\{[A-Za-z_][A-Za-z0-9_.]*\}/;
const CURRENCY_RANGE_RE =
  /^\d[\d,.]*(?:\s*(?:USD|RMB|CNY|EUR|GBP|JPY|HKD)|\s*(?:[kmbt]|万|亿)?\s*(?:[-+/,–—~～〜→⇒:(（[【;|]|->|=>|\b(?:to|and|or|vs\.?)\b))$/i;
const INLINE_BRACKET_CITATION_RE = /^\d+(?:[.,\s\-–—]+\d+)*$/;
const STANDALONE_PREFIX_RE = /^[ \t]*(?:>[ \t]*)*$/;
const LIST_PREFIX_RE = /^([ \t]*(?:>[ \t]*)*)((?:[-*+]|\d{1,9}[.)])[ \t]+)/;
const REF_DEF_LINE_RE = /^[ \t]*(?:>[ \t]*)*(?:(?:[-*+]|\d{1,9}[.)])[ \t]+)?\[[^\]]+\]:/;
const ENTITY_PUA_RE = /\uE200entity\uE202([^\uE201]*)\uE201/g;
const COMPLETE_PUA_RE = /\uE200[^\uE201]*\uE201/g;
const TRAILING_PUA_RE = /\uE200(?:[a-z_]+(?:\uE202[^\uE201\r\n]*)?)?$/;
const STRAY_PUA_RE = /[\uE200-\uE202]/g;

function stripModelControlTokens(text: string): string {
  return text
    .replace(ENTITY_PUA_RE, (_m, payload: string) => {
      try {
        const p: unknown = JSON.parse(payload);
        return Array.isArray(p) && typeof p[1] === "string" ? p[1] : "";
      } catch {
        return "";
      }
    })
    .replace(COMPLETE_PUA_RE, "")
    .replace(TRAILING_PUA_RE, "")
    .replace(STRAY_PUA_RE, "");
}

const collapseLineBreaks = (text: string): string =>
  !text.includes("\n")
    ? text
    : text
        .split("\n")
        .map((l, i, arr) => (i === 0 ? l.trimEnd() : i + 1 < arr.length ? l.trim() : l.trimStart()))
        .filter(Boolean)
        .join(" ");

const listIndentOf = (m: RegExpExecArray) => `${m[1] ?? ""}${" ".repeat((m[2] ?? "").length)}`;

function formatDisplayBlock(prefix: string, rawExpr: string): string {
  const norm = rawExpr.replace(/\r/g, "");
  const cleaned = prefix.includes(">")
    ? norm.replace(/^[ \t]*(?:>[ \t]?)+/gm, "").trim()
    : norm.trim();
  return `${prefix}$$\n${prefix ? cleaned.replace(/^/gm, prefix) : cleaned}\n${prefix}$$`;
}

function findInlineDoubleDollarClose(text: string, from: number, lineEnd: number): number {
  let esc = false;
  for (let k = from; k + 1 < lineEnd; k += 1) {
    const ch = text.charCodeAt(k);
    if (ch === 96) return -1;
    if (ch === 92) esc = !esc;
    else {
      if (ch === 36 && !esc) {
        const run = countRun(text, 36, k);
        if (run === 2) return k;
        k += run - 1;
      }
      esc = false;
    }
  }
  return -1;
}

interface LinkCache {
  paraStart: number;
  limit: number;
  lastLinkClose: number;
  pairs: Map<number, number>;
  parenPairs: Map<number, number>;
}

/** 在 `[from, endExclusive - 2]` 区间内倒序查找双字符序列，消除多段落无匹配时倒扫至索引 0 的 Θ(N²) 退化。 */
function findLastTwoChar(
  text: string,
  c0: number,
  c1: number,
  from: number,
  endExclusive: number,
): number {
  for (let i = endExclusive - 2; i >= from; i -= 1) {
    if (text.charCodeAt(i) === c0 && text.charCodeAt(i + 1) === c1) return i;
  }
  return -1;
}

/** 单遍 O(N) 预计算段落内 `[`→`]` 与各行 `(`→`)` 配对表，杜绝 LIFO 反向查找击穿缓存退化为 Θ(N²)。 */
function ensureParagraphLinkCache(text: string, start: number, cache: LinkCache): void {
  if (start >= cache.paraStart && start < cache.limit) return;
  const limit = findParagraphEnd(text, start + 1);
  cache.paraStart = start;
  cache.limit = limit;
  const lastParen = findLastTwoChar(text, 93, 40, start, limit);
  const lastRef = findLastTwoChar(text, 93, 91, start, limit);
  const last = Math.max(lastParen, lastRef);
  cache.lastLinkClose = last >= start ? last : -1;
  cache.pairs.clear();
  cache.parenPairs.clear();
  if (cache.lastLinkClose === -1) return;
  const stack: number[] = [];
  let esc = false;
  for (let i = start; i <= cache.lastLinkClose && i < limit; i += 1) {
    const ch = text.charCodeAt(i);
    if (ch === 92) {
      esc = !esc;
      continue;
    }
    if (!esc && ch === 96) {
      const { ticks, closeEnd } = scanInlineCodeSpan(text, i);
      i = (closeEnd !== -1 && closeEnd <= limit ? closeEnd : i + ticks) - 1;
      esc = false;
      continue;
    }
    if (!esc && ch === 91) stack.push(i);
    else if (!esc && ch === 93 && stack.length > 0) cache.pairs.set(stack.pop()!, i);
    esc = false;
  }
  if (lastParen < start) return;
  const parenStack: number[] = [];
  esc = false;
  for (let i = start; i < limit; i += 1) {
    const ch = text.charCodeAt(i);
    if (ch === 10) {
      parenStack.length = 0;
      esc = false;
      continue;
    }
    if (ch === 92) {
      esc = !esc;
      continue;
    }
    if (!esc && ch === 40) parenStack.push(i);
    else if (!esc && ch === 41 && parenStack.length > 0) {
      cache.parenPairs.set(parenStack.pop()!, i);
    }
    esc = false;
  }
}

/** 扫描 Markdown `[text](url)` / `[text][ref]` 结束索引（不跨空行，方括号与圆括号均段落级单遍预配严格 O(N)）。 */
function scanMarkdownLinkEnd(text: string, start: number, cache: LinkCache): number {
  ensureParagraphLinkCache(text, start, cache);
  if (cache.lastLinkClose === -1 || start > cache.lastLinkClose) return -1;
  const closeBracket = cache.pairs.get(start);
  if (closeBracket === undefined) return -1;
  const next = text.charCodeAt(closeBracket + 1);
  if (next === 91) {
    const nl = text.indexOf("\n", closeBracket + 2);
    const lineEnd = nl === -1 ? text.length : nl;
    const closeRef = text.indexOf("]", closeBracket + 2);
    return closeRef !== -1 && closeRef < lineEnd ? closeRef + 1 : -1;
  }
  if (next !== 40) return -1;
  const closeParen = cache.parenPairs.get(closeBracket + 1);
  return closeParen !== undefined ? closeParen + 1 : -1;
}

function trySkipDollarSpan(
  text: string,
  i: number,
  plainStart: number,
): { start: number; end: number; repl?: string } | null {
  const run = countRun(text, 36, i);
  if (run !== 2) return { start: i, end: i + run };
  const lineStart = text.lastIndexOf("\n", i - 1) + 1;
  const nl = text.indexOf("\n", i + 2);
  const lineEnd = nl === -1 ? text.length : nl;
  const contentEnd =
    lineEnd > lineStart && text.charCodeAt(lineEnd - 1) === 13 ? lineEnd - 1 : lineEnd;
  const before = text.slice(lineStart, i);
  if (
    lineStart >= plainStart &&
    STANDALONE_PREFIX_RE.test(before) &&
    TRAILING_HSPACE_RE.test(text.slice(i + 2, lineEnd)) &&
    nl !== -1
  ) {
    const open = openBlockFence(text.slice(lineStart, lineEnd));
    for (let pos = nl + 1; open && pos < text.length;) {
      const endNl = text.indexOf("\n", pos);
      const end = endNl === -1 ? text.length : endNl;
      const step = advanceBlockFence(text.slice(pos, end), open);
      if (step === "closed") return { start: lineStart, end };
      if (step === "exited" || endNl === -1) break;
      pos = endNl + 1;
    }
  }
  const close = findInlineDoubleDollarClose(text, i + 2, contentEnd);
  const expr = close !== -1 ? text.slice(i + 2, close) : "";
  if (close === -1 || !expr.trim() || isLikelyProseOrCode(expr.trim(), true)) return null;
  if (lineStart >= plainStart && TRAILING_HSPACE_RE.test(text.slice(close + 2, lineEnd))) {
    if (STANDALONE_PREFIX_RE.test(before))
      return { start: lineStart, end: lineEnd, repl: formatDisplayBlock(before, expr) };
    const listM = LIST_PREFIX_RE.exec(before);
    if (listM && before.length === listM[0].length)
      return {
        start: lineStart,
        end: lineEnd,
        repl: `${before}\n${formatDisplayBlock(listIndentOf(listM), expr)}`,
      };
  }
  return { start: i, end: close + 2 };
}

/** 跳过行内代码、Markdown 链接、引用定义及已闭合 `$$...$$`，对其余片段执行规范化。 */
function transformOutsideInlineCode(text: string, fn: (plain: string) => string): string {
  let out = "";
  let plainStart = 0;
  let i = 0;
  let esc = false;
  const linkCache: LinkCache = {
    paraStart: -1,
    limit: -1,
    lastLinkClose: -1,
    pairs: new Map(),
    parenPairs: new Map(),
  };
  const skip = (segStart: number, segEnd: number, raw?: string) => {
    if (segStart > plainStart) out += fn(text.slice(plainStart, segStart));
    out += raw ?? text.slice(segStart, segEnd);
    i = segEnd;
    plainStart = segEnd;
    esc = false;
  };
  while (i < text.length) {
    const ch = text.charCodeAt(i);
    if (ch === 92) {
      esc = !esc;
      i += 1;
      continue;
    }
    if (!esc && (i === 0 || text.charCodeAt(i - 1) === 10)) {
      const nl = text.indexOf("\n", i);
      const end = nl === -1 ? text.length : nl;
      if (REF_DEF_LINE_RE.test(text.slice(i, end))) {
        skip(i, end);
        continue;
      }
    }
    if (!esc && ch === 96) {
      const { ticks, closeEnd } = scanInlineCodeSpan(text, i);
      if (closeEnd !== -1) skip(i, closeEnd);
      else {
        i += ticks;
        esc = false;
      }
      continue;
    }
    if (!esc && ch === 91) {
      const linkEnd = scanMarkdownLinkEnd(text, i, linkCache);
      if (linkEnd !== -1) {
        skip(i, linkEnd);
        continue;
      }
    }
    if (!esc && ch === 36) {
      const skipped = trySkipDollarSpan(text, i, plainStart);
      if (skipped) skip(skipped.start, skipped.end, skipped.repl);
      else {
        i += 2;
        esc = false;
      }
      continue;
    }
    esc = false;
    i += 1;
  }
  return plainStart < text.length ? out + fn(text.slice(plainStart)) : out;
}

function findMatchingEscapedClose(
  chunk: string,
  from: number,
  open: number,
  close: number,
  allowBlank = false,
) {
  const limit = allowBlank ? chunk.length : findParagraphEnd(chunk, from);
  let esc = false;
  for (let j = from; j + 1 < limit; j += 1) {
    if (chunk.charCodeAt(j) !== 92) {
      esc = false;
      continue;
    }
    if (!esc) {
      const next = chunk.charCodeAt(j + 1);
      if (next === close) return j;
      if (next === open) return -1;
    }
    esc = !esc;
  }
  return -1;
}

function replaceBracketMath(
  chunk: string,
  i: number,
  cursor: number,
): { to: number; from?: number; repl?: string } {
  const lineStart = chunk.lastIndexOf("\n", i - 1) + 1;
  const before = chunk.slice(lineStart, i);
  const standalone =
    lineStart >= cursor && (STANDALONE_PREFIX_RE.test(before) || LIST_PREFIX_RE.test(before));
  const closeIdx = findMatchingEscapedClose(chunk, i + 2, 91, 93, standalone);
  if (closeIdx === -1) return { to: i + 2 };
  const rawExpr = chunk.slice(i + 2, closeIdx);
  const nl = chunk.indexOf("\n", closeIdx + 2);
  const lineEnd = nl === -1 ? chunk.length : nl;
  const after = chunk.slice(closeIdx + 2, lineEnd);
  const atEnd = TRAILING_HSPACE_RE.test(after);
  if (lineStart >= cursor && STANDALONE_PREFIX_RE.test(before) && atEnd) {
    return { from: lineStart, to: lineEnd, repl: formatDisplayBlock(before, rawExpr) };
  }
  const trimmed = rawExpr.replace(/\r/g, "").trim();
  const collapsed = collapseLineBreaks(trimmed);
  if (
    !collapsed ||
    INLINE_BRACKET_CITATION_RE.test(collapsed) ||
    isLikelyProseOrCode(collapsed, false) ||
    !isValidInlineLatex(collapsed)
  ) {
    return { to: closeIdx + 2 };
  }
  const listLead = LIST_PREFIX_RE.exec(before);
  if (listLead) {
    const indent = listIndentOf(listLead);
    const display = formatDisplayBlock(indent, rawExpr);
    const block =
      before.length === listLead[0].length ? display.slice(indent.length) : `\n${display}`;
    return {
      from: i,
      to: atEnd ? lineEnd : closeIdx + 2,
      repl: atEnd ? block : `${block}\n${indent}`,
    };
  }
  const quotePrefix = before.match(/^[ \t]*(?:>[ \t]*)+/)?.[0] ?? "";
  if (quotePrefix) {
    const display = formatDisplayBlock(quotePrefix, rawExpr);
    return {
      from: i,
      to: atEnd ? lineEnd : closeIdx + 2,
      repl: atEnd ? `\n${display}` : `\n${display}\n${quotePrefix}`,
    };
  }
  return { from: i, to: closeIdx + 2, repl: `\n$$\n${trimmed}\n$$\n` };
}

function normalizeMathChunk(chunk: string): string {
  if (!chunk.includes("\\[") && !chunk.includes("\\(")) return chunk;
  let out = "";
  let cursor = 0;
  let esc = false;
  for (let i = 0; i + 1 < chunk.length;) {
    if (chunk.charCodeAt(i) !== 92 || esc) {
      esc = false;
      i += 1;
      continue;
    }
    const delim = chunk.charCodeAt(i + 1);
    if (delim === 91) {
      const r = replaceBracketMath(chunk, i, cursor);
      if (r.repl !== undefined && r.from !== undefined) {
        out += chunk.slice(cursor, r.from) + r.repl;
        cursor = r.to;
      }
      i = r.to;
      esc = false;
    } else if (delim === 40) {
      const closeIdx = findMatchingEscapedClose(chunk, i + 2, 40, 41);
      const inner =
        closeIdx === -1
          ? ""
          : collapseLineBreaks(
              chunk
                .slice(i + 2, closeIdx)
                .replace(/\r/g, "")
                .trim(),
            );
      if (
        inner &&
        !inner.includes("$$") &&
        !isLikelyProseOrCode(inner, true) &&
        isValidInlineLatex(inner)
      ) {
        const prefix = chunk.slice(cursor, i);
        const padL = (prefix ? prefix.at(-1) : out.at(-1)) === "$" ? " " : "";
        const padR = chunk[closeIdx + 2] === "$" ? " " : "";
        out += `${prefix}${padL}$$${inner}$$${padR}`;
        cursor = closeIdx + 2;
      }
      i = closeIdx === -1 ? i + 2 : closeIdx + 2;
      esc = false;
    } else {
      esc = true;
      i += 1;
    }
  }
  return cursor === 0 ? chunk : out + chunk.slice(cursor);
}

/** 预处理非代码块正文（容器感知围栏状态机 + 4 空格缩进隔离 + CRLF 兼容）。 */
export function normalizeMathDelimiters(markdown: string): string {
  const needsPua = /[\uE200-\uE202]/.test(markdown);
  const needsMath = markdown.includes("\\(") || markdown.includes("\\[") || markdown.includes("$$");
  if (!needsPua && !needsMath) return markdown;
  const out: string[] = [];
  let plainBuf: string[] = [];
  let fence: BlockFence | null = null;
  let listIndent = 0;
  let afterBlank = true;
  let inIndented = false;
  const flushPlain = () => {
    if (plainBuf.length === 0) return;
    let block = plainBuf.join("\n");
    plainBuf = [];
    if (needsPua) block = stripModelControlTokens(block);
    if (needsMath) block = transformOutsideInlineCode(block, normalizeMathChunk);
    out.push(block);
  };
  for (const line of markdown.split("\n")) {
    const clean = line.replace(/\r$/, "");
    if (fence) {
      const step = advanceBlockFence(clean, fence);
      if (step !== "exited") {
        out.push(line);
        if (step === "closed") fence = null;
        continue;
      }
      fence = null;
    }
    if (clean.trim() === "") {
      plainBuf.push(line);
      afterBlank = true;
      continue;
    }
    const info = inspectContainerLine(clean, listIndent);
    if (info.isList) listIndent = info.markerW;
    else if (afterBlank && info.indent < listIndent && !info.isCode) listIndent = 0;
    inIndented = !info.isList && (afterBlank || inIndented) && info.isCode;
    afterBlank = false;
    const nextFence = inIndented ? null : openBlockFence(clean, listIndent);
    if (inIndented || nextFence) {
      flushPlain();
      fence = nextFence;
      out.push(line);
      continue;
    }
    plainBuf.push(line);
  }
  flushPlain();
  return out.join("\n");
}

function isLikelyProseOrCode(expr: string, explicit: boolean): boolean {
  if (!expr || expr[0] === " " || expr.at(-1) === " " || /[`\n\r]/.test(expr)) return true;
  if (CJK_RE.test(expr) && !LATEX_CMD_RE.test(expr)) return true;
  return !explicit && (TEMPLATE_VAR_RE.test(expr) || CURRENCY_RANGE_RE.test(expr.trim()));
}

const LATEX_VALID_CACHE = new Map<string, boolean>();
function isValidInlineLatex(expr: string): boolean {
  const cached = LATEX_VALID_CACHE.get(expr);
  if (cached !== undefined) return cached;
  let brace = 0;
  let env = 0;
  let ok = true;
  for (let i = 0; i < expr.length && ok; i += 1) {
    const ch = expr.charCodeAt(i);
    if (ch === 92) {
      ok =
        i + 1 < expr.length &&
        (expr.startsWith("\\begin{", i)
          ? (env += 1) > 0
          : !expr.startsWith("\\end{", i) || --env >= 0);
      i += 1;
    } else if (ch === 123) brace += 1;
    else if (ch === 125) ok = --brace >= 0;
    else if (
      ch === 37 ||
      (ch === 38 && env === 0) ||
      ((ch === 95 || ch === 94) && expr.charCodeAt(i + 1) === ch)
    )
      ok = false;
  }
  ok = ok && brace === 0 && env === 0;
  if (LATEX_VALID_CACHE.size >= 512)
    LATEX_VALID_CACHE.delete(LATEX_VALID_CACHE.keys().next().value ?? "");
  LATEX_VALID_CACHE.set(expr, ok);
  return ok;
}

function visit(node: MdastNode, source?: string) {
  if (!node.children) return;
  for (let i = 0; i < node.children.length; i += 1) {
    const child = node.children[i];
    if (!child) continue;
    if (child.type === "inlineMath") {
      const expr = child.value ?? "";
      const s = child.position?.start?.offset;
      const e = child.position?.end?.offset;
      const raw = source && s !== undefined && e !== undefined ? source.slice(s, e) : null;
      const explicit = raw
        ? raw.startsWith("$$") && raw.endsWith("$$") && raw.length >= 4
        : s !== undefined && e !== undefined && e - s >= expr.length + 4;
      const padded =
        !explicit && Boolean(raw && raw.length >= 3 && (raw[1] === " " || raw.at(-2) === " "));
      if (padded || isLikelyProseOrCode(expr, explicit) || !isValidInlineLatex(expr)) {
        const delim = explicit ? "$$" : "$";
        node.children[i] = {
          type: "text",
          value: raw && !raw.includes("\n") ? raw : `${delim}${expr}${delim}`,
        };
        continue;
      }
    }
    visit(child, source);
  }
}

/** remark 插件（置于 remarkMath 之后）：还原非合法行内公式，保留显式公式并防代码/金额/引用误触发。 */
export function remarkSafeMath() {
  return (tree: MdastNode, file?: { value?: unknown }) =>
    visit(tree, typeof file?.value === "string" ? file.value : undefined);
}
