// Markdown 非 `1.` 开头有序列表段落打断修复：
// CommonMark 规范仅允许 `1.` 紧贴上一段打断并起列表，大模型分段续编（如 `**第二段**\n6. ...`）会被吞成单行段落。
// 本模块在非代码块/公式/HTML 预格式区域内精准补齐空行，同时避免误伤正文换行的年份数字（如 `1984.`）。

import {
  advanceBlockFence,
  findUnescapedBacktick,
  inspectContainerLine,
  openBlockFence,
  scanInlineCodeSpan,
  stripBlockquotePrefix,
  type BlockFence,
} from "./markdownFences";
import { normalizeMathDelimiters } from "./remarkSafeMath";

const ORDERED_ITEM_RE = /^([ \t]*)(\d{1,9})([.)])[ \t]+\S/;
const ATX_HEADING_RE = /^[ \t]{0,3}#{1,6}(?:[ \t]+|$)/;
const THEMATIC_BREAK_RE = /^[ \t]{0,3}(?:(?:-[ \t]*){3,}|(?:\*[ \t]*){3,}|(?:_[ \t]*){3,})$/;
const REF_DEF_RE = /^[ \t]{0,3}\[[^\]]+\]:/;
const TABLE_ROW_RE = /^[ \t]*\|.*\|[ \t]*$/;
const BOLD_HEADING_RE = /^(?:\*\*[^*\n]+\*\*|__[^_\n]+__)[：:]?$/;
const COLON_INTRO_RE = /[：:][*_~`]*$/;
const CANDIDATE_RE = /\n[ \t]*(?:>[ \t]*)*[ \t]{0,3}\d{1,9}[.)][ \t]+\S/;

interface ParsedOrderedItem {
  indent: number;
  num: number;
  delim: "." | ")";
}

function measureCols(spaces: string): number {
  let cols = 0;
  for (let i = 0; i < spaces.length; i += 1) {
    cols += spaces.charCodeAt(i) === 9 ? 4 - (cols % 4) : 1;
  }
  return cols;
}

function leadingCols(text: string): number {
  let i = 0;
  while (i < text.length && (text.charCodeAt(i) === 32 || text.charCodeAt(i) === 9)) i += 1;
  return measureCols(text.slice(0, i));
}

function parseOrderedItem(rest: string): ParsedOrderedItem | null {
  const m = ORDERED_ITEM_RE.exec(rest);
  if (!m) return null;
  const indent = measureCols(m[1] ?? "");
  const num = Number.parseInt(m[2] ?? "", 10);
  if (!Number.isFinite(num)) return null;
  const delim = m[3] === ")" ? ")" : ".";
  return { indent, num, delim };
}

function isLeadInParagraph(trimmed: string): boolean {
  return BOLD_HEADING_RE.test(trimmed) || COLON_INTRO_RE.test(trimmed);
}

function isBlockBoundaryLine(rest: string, trimmed: string): boolean {
  return (
    ATX_HEADING_RE.test(rest) ||
    THEMATIC_BREAK_RE.test(rest) ||
    REF_DEF_RE.test(rest) ||
    TABLE_ROW_RE.test(trimmed)
  );
}

function extractQuotePrefix(line: string, depth: number): string {
  if (depth === 0) return "";
  let pos = 0;
  let seen = 0;
  while (pos < line.length && seen < depth) {
    let sp = 0;
    while (sp < 4 && line.charCodeAt(pos + sp) === 32) sp += 1;
    if (sp >= 4 || line.charCodeAt(pos + sp) !== 62) break;
    seen += 1;
    pos += sp + 1;
    if (line.charCodeAt(pos) === 32 || line.charCodeAt(pos) === 9) pos += 1;
  }
  return line.slice(0, pos).trimEnd();
}

const MAX_SEQ_LOOKAHEAD_LINES = 64;

/**
 * 向后有界探测（最多 64 行）是否存在连续编号（`num + 1`）的同级同分隔符有序列表项，
 * 允许跳过缩进续行或子列表，并避免交替分隔符逐级缩进触发 O(N³) 退化。
 */
function hasSequentialNextItem(
  lines: readonly string[],
  startIdx: number,
  quoteDepth: number,
  indent: number,
  num: number,
  delim: "." | ")",
  listIndent: number,
): boolean {
  const endIdx = Math.min(lines.length, startIdx + 1 + MAX_SEQ_LOOKAHEAD_LINES);
  for (let j = startIdx + 1; j < endIdx; j += 1) {
    const clean = (lines[j] ?? "").replace(/\r$/, "");
    const { depth, rest } = stripBlockquotePrefix(clean);
    if (depth !== quoteDepth) return false;
    if (rest.trim() === "") return false;
    if (openBlockFence(clean, listIndent) !== null) return false;
    const cols = leadingCols(rest);
    if (cols > indent) continue;
    if (cols < indent) return false;
    const next = parseOrderedItem(rest);
    return next !== null && next.delim === delim && next.num === num + 1;
  }
  return false;
}

function updateSimpleHtmlState(line: string, state: { inPre: boolean; inComment: boolean }): void {
  if (!state.inPre && !state.inComment && !line.includes("<")) return;
  const lower = line.toLowerCase();
  let i = 0;
  while (i < lower.length) {
    if (state.inComment) {
      const end = lower.indexOf("-->", i);
      if (end < 0) return;
      state.inComment = false;
      i = end + 3;
      continue;
    }
    const lt = lower.indexOf("<", i);
    if (lt < 0) return;
    if (!state.inPre) {
      const tick = findUnescapedBacktick(lower, i);
      if (tick >= 0 && tick < lt) {
        const { ticks, closeEnd } = scanInlineCodeSpan(lower, tick);
        i = closeEnd !== -1 ? closeEnd : tick + ticks;
        continue;
      }
      if (lower.startsWith("<!--", lt)) {
        if (lower.startsWith("<!-->", lt) || lower.startsWith("<!--->", lt)) {
          i = lt + (lower[lt + 4] === ">" ? 5 : 6);
          continue;
        }
        state.inComment = true;
        i = lt + 4;
        continue;
      }
      if (/^<pre(?:\s|>|\/|$)/.test(lower.slice(lt))) {
        state.inPre = true;
        i = lt + 4;
        continue;
      }
    } else if (/^<\/pre\s*>/.test(lower.slice(lt))) {
      state.inPre = false;
      i = lt + 6;
      continue;
    }
    i = lt + 1;
  }
}

interface OrderedFrame {
  quoteDepth: number;
  indent: number;
  markerW: number;
  delim: "." | ")";
}

interface PrevLineMeta {
  quoteDepth: number;
  indent: number;
  trimmed: string;
  isBlank: boolean;
  isCode: boolean;
  isBoundary: boolean;
  orderedDelim: "." | ")" | null;
}

/** 为紧贴段落的非 `1.` 开头有序列表补齐前置空行（保留引用前缀，感知列表缩进并跳过围栏/缩进码/`<pre>`）。 */
export function normalizeOrderedLists(source: string): string {
  if (!source.includes("\n") || !CANDIDATE_RE.test(source)) return source;

  const lines = source.split("\n");
  const out: string[] = [];
  let fence: BlockFence | null = null;
  const html = { inPre: false, inComment: false };
  const orderedStack: OrderedFrame[] = [];
  let listIndent = 0;
  let prevQuoteDepth: number | null = null;
  let prev: PrevLineMeta | null = null;
  let changed = false;

  for (let i = 0; i < lines.length; i += 1) {
    const raw = lines[i] ?? "";
    const clean = raw.replace(/\r$/, "");

    if (fence !== null) {
      const step = advanceBlockFence(clean, fence);
      if (step !== "exited") {
        out.push(raw);
        prev = null;
        if (step === "closed") fence = null;
        continue;
      }
      fence = null;
    }

    const wasInHtml = html.inPre || html.inComment;
    const { depth, rest } = stripBlockquotePrefix(clean);
    const trimmed = rest.trim();
    const isBlank = trimmed === "";

    if (isBlank) {
      out.push(raw);
      updateSimpleHtmlState(clean, html);
      prev =
        html.inPre || html.inComment
          ? null
          : {
              quoteDepth: depth,
              indent: 0,
              trimmed: "",
              isBlank: true,
              isCode: false,
              isBoundary: false,
              orderedDelim: null,
            };
      continue;
    }

    if (prevQuoteDepth !== null && prevQuoteDepth !== depth) {
      listIndent = 0;
      orderedStack.length = 0;
    }
    prevQuoteDepth = depth;

    const indent = leadingCols(rest);
    const info = wasInHtml ? null : inspectContainerLine(clean, listIndent);
    const isIndentedCode: boolean =
      info !== null &&
      !info.isList &&
      info.isCode &&
      (prev === null || prev.isBlank || prev.isCode);

    if (
      !wasInHtml &&
      prev?.isBlank &&
      info &&
      !info.isList &&
      !info.isCode &&
      indent < listIndent
    ) {
      listIndent = 0;
    }

    if (!wasInHtml && !isIndentedCode) {
      const opened = openBlockFence(clean, listIndent);
      if (opened !== null) {
        if (info?.isList) listIndent = info.markerW;
        fence = opened;
        out.push(raw);
        prev = null;
        continue;
      }
    }

    const ordered: ParsedOrderedItem | null =
      !wasInHtml && !isIndentedCode ? parseOrderedItem(rest) : null;
    const isBoundary = isBlockBoundaryLine(rest, trimmed);

    if (!wasInHtml && !isIndentedCode) {
      if (isBoundary) {
        orderedStack.length = 0;
      } else if (prev?.isBlank) {
        while (orderedStack.length > 0) {
          const top = orderedStack[orderedStack.length - 1]!;
          const sameItem =
            ordered !== null && top.indent === ordered.indent && top.delim === ordered.delim;
          if (indent < top.markerW && !sameItem) orderedStack.pop();
          else break;
        }
      } else if (
        (!ordered && info?.isList) ||
        (!ordered && indent === 0 && BOLD_HEADING_RE.test(trimmed))
      ) {
        while (orderedStack.length > 0 && indent < orderedStack[orderedStack.length - 1]!.markerW) {
          orderedStack.pop();
        }
      }
    }

    const inActiveOrdered =
      ordered !== null &&
      orderedStack.some(
        (f) => f.quoteDepth === depth && f.indent === ordered.indent && f.delim === ordered.delim,
      );

    if (
      ordered &&
      !inActiveOrdered &&
      ordered.num !== 1 &&
      prev &&
      !prev.isBlank &&
      !prev.isCode &&
      !prev.isBoundary &&
      prev.quoteDepth === depth &&
      prev.orderedDelim !== ordered.delim &&
      ordered.indent <= prev.indent + 3
    ) {
      const isSeq = hasSequentialNextItem(
        lines,
        i,
        depth,
        ordered.indent,
        ordered.num,
        ordered.delim,
        listIndent,
      );
      const isIntro = ordered.num >= 2 && ordered.num <= 999 && isLeadInParagraph(prev.trimmed);
      if (isSeq || isIntro) {
        out.push(extractQuotePrefix(clean, depth));
        changed = true;
      }
    }

    if (!wasInHtml && !isIndentedCode && info?.isList) {
      listIndent = info.markerW;
      if (ordered) {
        while (
          orderedStack.length > 0 &&
          orderedStack[orderedStack.length - 1]!.indent > ordered.indent
        ) {
          orderedStack.pop();
        }
        const top = orderedStack[orderedStack.length - 1];
        if (
          top &&
          top.quoteDepth === depth &&
          top.indent === ordered.indent &&
          top.delim === ordered.delim
        ) {
          top.markerW = Math.max(top.markerW, info.markerW);
        } else {
          if (top && top.indent === ordered.indent) orderedStack.pop();
          orderedStack.push({
            quoteDepth: depth,
            indent: ordered.indent,
            markerW: info.markerW,
            delim: ordered.delim,
          });
        }
      }
    }

    out.push(raw);
    updateSimpleHtmlState(clean, html);
    prev =
      html.inPre || html.inComment
        ? null
        : {
            quoteDepth: depth,
            indent,
            trimmed,
            isBlank: false,
            isCode: isIndentedCode,
            isBoundary,
            orderedDelim: ordered ? ordered.delim : null,
          };
  }

  return changed ? out.join("\n") : source;
}

/** Markdown 块统一预处理入口：数学公式定界符归一化 + 非 `1.` 有序列表段落打断修复。 */
export function normalizeMarkdownBlock(source: string): string {
  return normalizeOrderedLists(normalizeMathDelimiters(source));
}
