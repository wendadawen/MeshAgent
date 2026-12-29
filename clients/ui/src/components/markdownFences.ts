// Markdown 容器与围栏行状态机：供流式分块与数学公式边界归一化共享（剥离引用前缀、缩进测算、行内代码与围栏开闭）。

export interface BlockFence {
  code: number; // 96=` 126=~ 36=$
  len: number;
  quoteDepth: number;
  maxCloseIndent: number;
}

const THEMATIC_BREAK_RE = /^[ \t]{0,3}(?:(?:-[ \t]*){3,}|(?:\*[ \t]*){3,}|(?:_[ \t]*){3,})$/;
const LIST_MARKER_RE = /^(?:[-*+]|\d{1,9}[.)])[ \t]+/;
export const TRAILING_HSPACE_RE = /^[ \t]*\r?$/;
const BLANK_LINE_RE = /\n[ \t]*\r?\n/g;

export const findParagraphEnd = (text: string, from: number): number => {
  BLANK_LINE_RE.lastIndex = from;
  return BLANK_LINE_RE.exec(text)?.index ?? text.length;
};

export const countRun = (text: string, code: number, from = 0): number => {
  let n = 0;
  while (text.charCodeAt(from + n) === code) n += 1;
  return n;
};

/** 剥离行首 blockquote `>` 前缀，返回引用深度与剩余文本。 */
export function stripBlockquotePrefix(line: string): { depth: number; rest: string } {
  let pos = 0;
  let depth = 0;
  while (pos < line.length) {
    let sp = 0;
    while (sp < 4 && line.charCodeAt(pos + sp) === 32) sp += 1;
    if (sp >= 4 || line.charCodeAt(pos + sp) !== 62) break;
    depth += 1;
    pos += sp + 1;
    const next = line.charCodeAt(pos);
    if (next === 32 || next === 9) pos += 1;
  }
  return { depth, rest: line.slice(pos) };
}

function measureIndent(text: string): { cols: number; pos: number } {
  let cols = 0;
  let pos = 0;
  for (; pos < text.length; pos += 1) {
    const ch = text.charCodeAt(pos);
    if (ch === 32) cols += 1;
    else if (ch === 9) cols += 4 - (cols % 4);
    else break;
  }
  return { cols, pos };
}

/** 计算相对列表内容列的缩进信息，识别 4 空格缩进码与列表项前缀。 */
export function inspectContainerLine(clean: string, listIndent = 0) {
  const { depth: q, rest } = stripBlockquotePrefix(clean);
  const { cols: indent, pos } = measureIndent(rest);
  const afterLead = rest.slice(pos);
  const isCode = indent >= listIndent + 4;
  const m = !isCode && !THEMATIC_BREAK_RE.test(rest) ? LIST_MARKER_RE.exec(afterLead) : null;
  if (!m) return { q, content: afterLead, indent, markerW: 0, isCode, isList: false };
  const markerW = indent + m[0].length;
  const after = afterLead.slice(m[0].length);
  const inner = measureIndent(after);
  return {
    q,
    content: after.slice(inner.pos),
    indent: markerW + inner.cols,
    markerW,
    isCode: inner.cols >= 4,
    isList: true,
  };
}

/** 判断索引位置是否被奇数个连续反斜杠转义。 */
export function isEscapedAt(text: string, idx: number): boolean {
  let bs = 0;
  for (let k = idx - 1; k >= 0 && text.charCodeAt(k) === 92; k -= 1) bs += 1;
  return bs % 2 === 1;
}

/** 从指定偏移起查找下一个未被反斜杠转义的反引号位置。 */
export function findUnescapedBacktick(text: string, from: number): number {
  let idx = text.indexOf("`", from);
  while (idx !== -1 && isEscapedAt(text, idx)) idx = text.indexOf("`", idx + 1);
  return idx;
}

/** CommonMark 行内代码反引号扫描器（遇空行中止，保证流式分块与整段一致）。 */
export function scanInlineCodeSpan(text: string, start: number) {
  let ticks = 1;
  while (text.charCodeAt(start + ticks) === 96) ticks += 1;
  const limit = findParagraphEnd(text, start + ticks);
  const opener = "`".repeat(ticks);
  for (
    let close = text.indexOf(opener, start + ticks);
    close !== -1 && close + ticks <= limit;
    close = text.indexOf(opener, close + 1)
  ) {
    if (text.charCodeAt(close - 1) !== 96 && text.charCodeAt(close + ticks) !== 96) {
      return { ticks, closeEnd: close + ticks };
    }
  }
  return { ticks, closeEnd: -1 };
}

const isFenceCode = (ch: number) => ch === 96 || ch === 126;

/** 识别围栏代码块（`` ` ``/`~`）或块级公式（`$$`/`$$$`）起始行；隔离 4 空格缩进码。 */
export function openBlockFence(line: string, listIndent = 0): BlockFence | null {
  const info = inspectContainerLine(line.replace(/\r$/, ""), listIndent);
  if (info.isCode || !info.content) return null;
  const ch = info.content.charCodeAt(0);
  const run = isFenceCode(ch) || ch === 36 ? countRun(info.content, ch) : 0;
  if (isFenceCode(ch) && run >= 3 && !(ch === 96 && info.content.slice(run).includes("`"))) {
    return {
      code: ch,
      len: run,
      quoteDepth: info.q,
      maxCloseIndent: (info.isList ? info.markerW : listIndent) + 3,
    };
  }
  if (ch === 36 && run >= 2 && TRAILING_HSPACE_RE.test(info.content.slice(run))) {
    return { code: 36, len: run, quoteDepth: info.q, maxCloseIndent: Infinity };
  }
  return null;
}

/** 推进围栏/块公式状态：引用深度下降时返回 `exited`（交由调用方按普通行重处理）。 */
export function advanceBlockFence(line: string, fence: BlockFence): "inside" | "closed" | "exited" {
  const { depth, rest } = stripBlockquotePrefix(line.replace(/\r$/, ""));
  if (depth < fence.quoteDepth) return "exited";
  if (depth > fence.quoteDepth) return "inside";
  const { cols, pos } = measureIndent(rest);
  if (cols > fence.maxCloseIndent) return "inside";
  const run = countRun(rest, fence.code, pos);
  return run >= fence.len && TRAILING_HSPACE_RE.test(rest.slice(pos + run)) ? "closed" : "inside";
}
