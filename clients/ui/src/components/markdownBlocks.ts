// Markdown 流式增量分块与跨块风险探测：单源行状态机 O(L) 扫描围栏、块级公式、HTML 注释与 `<details>`/`<pre>`，支持已定稿前缀缓存复用。

import { normalizeMarkdownBlock } from "./markdownLists";
import {
  advanceBlockFence,
  inspectContainerLine,
  openBlockFence,
  scanInlineCodeSpan,
  stripBlockquotePrefix,
  type BlockFence,
} from "./remarkSafeMath";

type MathBracketState = { quoteDepth: number } | null;

const INDENTED_CONTINUATION_RE = /^(?: {2,}|\t)/;
const THEMATIC_BREAK_RE = /^[ \t]{0,3}(?:(?:-[ \t]*){3,}|(?:\*[ \t]*){3,}|(?:_[ \t]*){3,})$/;
const LIST_ITEM_RE = /^[ \t]{0,3}(?:[-*+]|\d{1,9}[.)])(?:[ \t]+|$)/;
const CROSS_BLOCK_DEF_LINE_RE =
  /^[ \t]*(?:>[ \t]*)*(?:(?:[-*+]|\d{1,9}[.)])[ \t]+)?\[(?:\^[^\]]+|[^\]]+)\]:/;

function isListItemLine(clean: string): boolean {
  const { rest } = stripBlockquotePrefix(clean);
  return !THEMATIC_BREAK_RE.test(rest) && LIST_ITEM_RE.test(rest);
}

function shouldKeepAcrossBlank(clean: string, inList: boolean): boolean {
  return INDENTED_CONTINUATION_RE.test(clean) || (inList && isListItemLine(clean));
}

function nextListContext(clean: string, prevInList: boolean, afterBlank: boolean): boolean {
  if (isListItemLine(clean)) return true;
  if (prevInList && INDENTED_CONTINUATION_RE.test(clean)) return true;
  if (prevInList && !afterBlank) return true;
  return false;
}

/** 扫描单行在非行内代码区域的 `\[...\]` 跨行公式开闭状态。 */
function advanceBracketMathState(
  clean: string,
  state: MathBracketState,
): { state: MathBracketState; exited: boolean } {
  if (
    state !== null &&
    stripBlockquotePrefix(clean).depth < state.quoteDepth &&
    clean.trim() !== ""
  ) {
    return { state: null, exited: true };
  }
  if (!clean.includes("\\[") && !clean.includes("\\]")) return { state, exited: false };

  let cur: MathBracketState = state;
  const len = clean.length;
  let escaped = false;
  let i = 0;
  while (i < len) {
    const ch = clean.charCodeAt(i);
    if (cur === null && ch === 96 && !escaped) {
      const { ticks, closeEnd } = scanInlineCodeSpan(clean, i);
      i = closeEnd !== -1 ? closeEnd : i + ticks;
      escaped = false;
      continue;
    }
    if (ch === 92) {
      if (!escaped && i + 1 < len) {
        const next = clean.charCodeAt(i + 1);
        if (cur === null && next === 91) {
          cur = { quoteDepth: stripBlockquotePrefix(clean).depth };
          i += 2;
          escaped = false;
          continue;
        }
        if (cur !== null && next === 93) {
          cur = null;
          i += 2;
          escaped = false;
          continue;
        }
      }
      escaped = !escaped;
      i += 1;
      continue;
    }
    escaped = false;
    i += 1;
  }
  return { state: cur, exited: false };
}

interface TagScanState {
  depth: number;
  inOpenTag: boolean;
  quote: number;
  lastNonSpace: number;
}

interface HtmlBlockState {
  details: TagScanState;
  pre: TagScanState;
  table: TagScanState;
  inComment: boolean;
}

function createTagState(): TagScanState {
  return { depth: 0, inOpenTag: false, quote: 0, lastNonSpace: 0 };
}

function isTagSpace(ch: number): boolean {
  return ch === 32 || ch === 9 || ch === 10 || ch === 13;
}

/** 消费 HTML 起始标签：`<details>`/`<pre>`/`<table>` 均非 HTML5 void 元素，不将尾斜杠视为自闭合。 */
function consumeOpenTag(lower: string, from: number, state: TagScanState): number {
  const len = lower.length;
  for (let i = from; i < len; i += 1) {
    const ch = lower.charCodeAt(i);
    if (state.quote !== 0) {
      if (ch === state.quote) state.quote = 0;
      state.lastNonSpace = ch;
      continue;
    }
    if (ch === 34 || ch === 39) {
      state.quote = ch;
      state.lastNonSpace = ch;
      continue;
    }
    if (ch === 62) {
      state.depth += 1;
      state.inOpenTag = false;
      state.quote = 0;
      state.lastNonSpace = 0;
      return i + 1;
    }
    if (!isTagSpace(ch)) state.lastNonSpace = ch;
  }
  return len;
}

function scanTrackedTag(
  lower: string,
  nextLt: number,
  tagName: string,
  state: TagScanState,
): number | -1 {
  const len = lower.length;
  const openPrefix = `<${tagName}`;
  const closePrefix = `</${tagName}`;
  if (lower.startsWith(openPrefix, nextLt)) {
    const after = nextLt + openPrefix.length;
    const ch = after < len ? lower.charCodeAt(after) : -1;
    if (after === len || isTagSpace(ch) || ch === 62 || ch === 47) {
      state.inOpenTag = true;
      state.quote = 0;
      state.lastNonSpace = 0;
      return consumeOpenTag(lower, after, state);
    }
  } else if (lower.startsWith(closePrefix, nextLt)) {
    let closeIdx = nextLt + closePrefix.length;
    while (closeIdx < len && isTagSpace(lower.charCodeAt(closeIdx))) closeIdx += 1;
    if (closeIdx < len && lower.charCodeAt(closeIdx) === 62) {
      state.depth = Math.max(0, state.depth - 1);
      return closeIdx + 1;
    }
  }
  return -1;
}

function isEscapedAt(text: string, idx: number): boolean {
  let bs = 0;
  for (let k = idx - 1; k >= 0 && text.charCodeAt(k) === 92; k -= 1) bs += 1;
  return bs % 2 === 1;
}

function findUnescapedBacktick(lower: string, from: number): number {
  let idx = lower.indexOf("`", from);
  while (idx !== -1 && isEscapedAt(lower, idx)) {
    idx = lower.indexOf("`", idx + 1);
  }
  return idx;
}

function scanHtmlBlockLine(line: string, html: HtmlBlockState): void {
  if (
    !html.inComment &&
    !html.details.inOpenTag &&
    !html.pre.inOpenTag &&
    !html.table.inOpenTag &&
    !line.includes("<")
  ) {
    return;
  }
  const lower = line.toLowerCase();
  const len = lower.length;
  let i = 0;
  for (const tagState of [html.details, html.pre, html.table]) {
    if (tagState.inOpenTag) {
      i = consumeOpenTag(lower, 0, tagState);
      if (i >= len) return;
      break;
    }
  }
  while (i < len) {
    if (html.inComment) {
      const endIdx = lower.indexOf("-->", i);
      if (endIdx < 0) return;
      html.inComment = false;
      i = endIdx + 3;
      continue;
    }
    const nextLt = lower.indexOf("<", i);
    if (nextLt < 0) return;
    // `<pre>` 内忽略 `<details>`/`<table>` 与反引号，仅跟踪 `<pre>` 自身开闭。
    if (html.pre.depth > 0) {
      const afterPre = scanTrackedTag(lower, nextLt, "pre", html.pre);
      i = afterPre !== -1 ? afterPre : nextLt + 1;
      continue;
    }
    const nextTick = findUnescapedBacktick(lower, i);
    if (nextTick >= 0 && nextTick < nextLt) {
      const { ticks, closeEnd } = scanInlineCodeSpan(lower, nextTick);
      i = closeEnd !== -1 ? closeEnd : nextTick + ticks;
      continue;
    }
    if (lower.startsWith("<!--", nextLt)) {
      if (lower.startsWith("<!-->", nextLt) || lower.startsWith("<!--->", nextLt)) {
        i = nextLt + (lower[nextLt + 4] === ">" ? 5 : 6);
        continue;
      }
      html.inComment = true;
      i = nextLt + 4;
      continue;
    }
    const afterPre = scanTrackedTag(lower, nextLt, "pre", html.pre);
    if (afterPre !== -1) {
      i = afterPre;
      continue;
    }
    const afterDetails = scanTrackedTag(lower, nextLt, "details", html.details);
    if (afterDetails !== -1) {
      i = afterDetails;
      continue;
    }
    const afterTable = scanTrackedTag(lower, nextLt, "table", html.table);
    i = afterTable !== -1 ? afterTable : nextLt + 1;
  }
}

/** O(L) 统计一行里真实的 `<details>` 开闭深度（忽略行内反引号与转义反引号）。 */
export function scanDetailsDepth(line: string, depth: number): number {
  const html: HtmlBlockState = {
    details: { depth, inOpenTag: false, quote: 0, lastNonSpace: 0 },
    pre: createTagState(),
    table: createTagState(),
    inComment: false,
  };
  scanHtmlBlockLine(line, html);
  return html.details.depth;
}

function insideProtectedHtml(html: HtmlBlockState): boolean {
  return (
    html.inComment ||
    html.details.depth > 0 ||
    html.details.inOpenTag ||
    html.pre.depth > 0 ||
    html.pre.inOpenTag ||
    html.table.depth > 0 ||
    html.table.inOpenTag
  );
}

interface LineWalkCallbacks {
  onLine?: (line: string, lineEnd: number, hasNewline: boolean) => void;
  onBlank?: (line: string, lineEnd: number, hasNewline: boolean, seenContent: boolean) => void;
  onAfterBlank?: (keep: boolean, lineEnd: number, hasNewline: boolean) => boolean | void;
  onTopContent?: (clean: string) => boolean | void;
}

/** 单源顶层行状态机：统一驱动跨块定义检测、整篇分块与流式增量分块。 */
function walkMarkdownLines(text: string, callbacks: LineWalkCallbacks): BlockFence | null {
  const lines = text.split("\n");
  let fence: BlockFence | null = null;
  let bracketMath: MathBracketState = null;
  const html: HtmlBlockState = {
    details: createTagState(),
    pre: createTagState(),
    table: createTagState(),
    inComment: false,
  };
  let inList = false;
  let listContentIndent = 0;
  let inIndentedCode = false;
  let seenContent = false;
  let hasPendingBlank = false;
  let cursor = 0;

  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx] ?? "";
    const clean = line.replace(/\r$/, "");
    const hasNewline = idx < lines.length - 1;
    const lineEnd = cursor + line.length + (hasNewline ? 1 : 0);
    cursor = lineEnd;

    if (fence) {
      const step = advanceBlockFence(clean, fence);
      if (step !== "exited") {
        callbacks.onLine?.(line, lineEnd, hasNewline);
        if (step === "closed") fence = null;
        continue;
      }
      fence = null;
    }
    if (bracketMath !== null) {
      const step = advanceBracketMathState(clean, bracketMath);
      if (!step.exited) {
        callbacks.onLine?.(line, lineEnd, hasNewline);
        bracketMath = step.state;
        continue;
      }
      bracketMath = null;
    }
    if (!insideProtectedHtml(html) && clean.trim() === "") {
      callbacks.onBlank?.(line, lineEnd, hasNewline, seenContent);
      if (seenContent) hasPendingBlank = true;
      continue;
    }

    const afterBlank = hasPendingBlank;
    if (afterBlank) {
      const keep = shouldKeepAcrossBlank(clean, inList);
      hasPendingBlank = false;
      if (!keep) {
        inList = false;
        listContentIndent = 0;
      }
      if (callbacks.onAfterBlank?.(keep, lineEnd, hasNewline) === true) return fence;
    }

    const info = inspectContainerLine(clean, listContentIndent);
    if (info.isList) {
      listContentIndent = info.markerW;
      inIndentedCode = false;
    } else if ((afterBlank || !seenContent) && info.isCode) {
      inIndentedCode = true;
    } else if (inIndentedCode && info.isCode) {
      inIndentedCode = true;
    } else {
      inIndentedCode = false;
    }

    if (inIndentedCode) {
      seenContent = true;
      callbacks.onLine?.(line, lineEnd, hasNewline);
      continue;
    }

    const nextFence = openBlockFence(clean, listContentIndent);
    if (nextFence) {
      fence = nextFence;
      inList = nextListContext(clean, inList, afterBlank);
      seenContent = true;
      callbacks.onLine?.(line, lineEnd, hasNewline);
      continue;
    }
    const nextMath = advanceBracketMathState(clean, null);
    if (nextMath.state !== null) {
      bracketMath = nextMath.state;
      inList = nextListContext(clean, inList, afterBlank);
      seenContent = true;
      callbacks.onLine?.(line, lineEnd, hasNewline);
      continue;
    }

    if (callbacks.onTopContent?.(clean) === true) return fence;
    scanHtmlBlockLine(clean, html);
    inList = nextListContext(clean, inList, afterBlank);
    seenContent = true;
    callbacks.onLine?.(line, lineEnd, hasNewline);
  }
  return fence;
}

/** 检测整篇文本是否含跨块链接/脚注定义（含引用/列表/3+行多行标签）、松散列表或缩进续段。 */
export function hasCrossBlockDefinitions(source: string): boolean {
  let found = false;
  let bracketDepth = 0;
  walkMarkdownLines(source, {
    onBlank: () => {
      bracketDepth = 0;
    },
    onAfterBlank: (keep) => {
      bracketDepth = 0;
      if (keep) {
        found = true;
        return true;
      }
      return undefined;
    },
    onTopContent: (clean) => {
      if (clean.includes("]:")) {
        if (
          CROSS_BLOCK_DEF_LINE_RE.test(clean) ||
          (bracketDepth > 0 && /[^\]]*\]:(?:\s|$)/.test(clean))
        ) {
          found = true;
          return true;
        }
      }
      const { rest } = stripBlockquotePrefix(clean);
      let esc = false;
      for (let i = 0; i < rest.length; i += 1) {
        const ch = rest.charCodeAt(i);
        if (ch === 92) {
          esc = !esc;
          continue;
        }
        if (!esc) {
          if (ch === 91) bracketDepth += 1;
          else if (ch === 93 && bracketDepth > 0) bracketDepth -= 1;
        }
        esc = false;
      }
      return undefined;
    },
  });
  return found;
}

/** 流式分块器：按顶层空行切分独立块（保护围栏、`$$`/`$$$`/`\[...\]`、`<details>`/`<pre>`/HTML 注释与松散列表）。 */
export function splitStreamingBlocks(source: string): string[] {
  const blocks: string[] = [];
  let buf: string[] = [];
  let pendingBlanks: string[] = [];

  walkMarkdownLines(source, {
    onBlank: (line) => {
      if (buf.length > 0) pendingBlanks.push(line);
    },
    onAfterBlank: (keep) => {
      if (pendingBlanks.length === 0) return;
      if (keep) {
        buf.push(...pendingBlanks);
      } else {
        blocks.push(buf.join("\n"));
        buf = [];
      }
      pendingBlanks = [];
    },
    onLine: (line) => {
      buf.push(line);
    },
  });

  if (buf.length > 0) blocks.push(buf.join("\n"));
  return blocks.length > 0 ? blocks : [source];
}

interface StreamingBlockCache {
  rawSource: string;
  stableOffset: number;
  stablePrefix: string;
  stableBlocks: string[];
  blocks: string[];
  lastTailRaw: string;
  lastTailNormalized: string;
  lastTailFence: BlockFence | null;
  lastCanAppend: boolean;
}

export function createStreamingBlockCache(): StreamingBlockCache {
  return {
    rawSource: "",
    stableOffset: 0,
    stablePrefix: "",
    stableBlocks: [],
    blocks: [],
    lastTailRaw: "",
    lastTailNormalized: "",
    lastTailFence: null,
    lastCanAppend: false,
  };
}

function tailDeltaMayCloseFence(delta: string, fence: BlockFence): boolean {
  const ch = String.fromCharCode(fence.code);
  return (
    delta.includes(ch.repeat(Math.min(fence.len, 2))) ||
    (fence.quoteDepth > 0 && delta.includes("\n"))
  );
}

/** 增量流式分块与公式预处理：仅对未定稿尾段重新切分和归一化（未闭合围栏 O(delta) 快路径）。 */
export function updateStreamingBlocks(cache: StreamingBlockCache, rawText: string): string[] {
  const canAppend =
    cache.rawSource.length > 0 &&
    rawText.length >= cache.stableOffset &&
    (cache.stableOffset === 0 || rawText.startsWith(cache.stablePrefix));

  const startOffset = canAppend ? cache.stableOffset : 0;
  const stableBlocks = canAppend ? cache.stableBlocks : [];
  const tailSlice = rawText.slice(startOffset);

  if (canAppend && tailSlice === cache.lastTailRaw && cache.blocks.length > 0) {
    cache.rawSource = rawText;
    cache.lastCanAppend = true;
    return cache.blocks;
  }

  // 未闭合围栏快路径：追加内容不含围栏关闭候选时直接拼接尾块，避免 O(N²) 全量重扫。
  if (
    canAppend &&
    cache.lastTailFence !== null &&
    cache.blocks.length > 0 &&
    rawText.length > cache.rawSource.length &&
    tailSlice.startsWith(cache.lastTailRaw)
  ) {
    const delta = tailSlice.slice(cache.lastTailRaw.length);
    if (!tailDeltaMayCloseFence(delta, cache.lastTailFence)) {
      const nextTailNorm = cache.lastTailNormalized + delta;
      const nextBlocks = [...cache.blocks.slice(0, -1), nextTailNorm];
      cache.rawSource = rawText;
      cache.lastTailRaw = tailSlice;
      cache.lastTailNormalized = nextTailNorm;
      cache.lastCanAppend = true;
      cache.blocks = nextBlocks;
      return nextBlocks;
    }
  }

  const newlyStable: string[] = [];
  const volatileBlocks: string[] = [];
  let buf: string[] = [];
  let pendingBlanks: string[] = [];
  let pendingSplitEnd = 0;
  let newStableRelOffset = 0;

  const endFence = walkMarkdownLines(tailSlice, {
    onBlank: (line, lineEnd, hasNewline) => {
      if (buf.length > 0) {
        pendingBlanks.push(line);
        if (hasNewline) pendingSplitEnd = lineEnd;
      } else if (hasNewline && volatileBlocks.length === 0) {
        newStableRelOffset = lineEnd;
      }
    },
    onAfterBlank: (keep, _lineEnd, hasNewline) => {
      if (pendingBlanks.length === 0) return;
      if (keep) {
        buf.push(...pendingBlanks);
      } else {
        const finalized = normalizeMarkdownBlock(buf.join("\n"));
        if (hasNewline && volatileBlocks.length === 0 && pendingSplitEnd > 0) {
          newlyStable.push(finalized);
          newStableRelOffset = pendingSplitEnd;
        } else {
          volatileBlocks.push(finalized);
        }
        buf = [];
      }
      pendingBlanks = [];
      pendingSplitEnd = 0;
    },
    onLine: (line) => {
      buf.push(line);
    },
  });

  const tailRaw = buf.join("\n");
  const mergedStable = newlyStable.length > 0 ? [...stableBlocks, ...newlyStable] : stableBlocks;
  const tailNorm =
    tailRaw === cache.lastTailRaw && newlyStable.length === 0 && volatileBlocks.length === 0
      ? cache.lastTailNormalized
      : tailRaw
        ? endFence !== null && tailRaw.startsWith(cache.lastTailRaw) && volatileBlocks.length === 0
          ? cache.lastTailNormalized + tailRaw.slice(cache.lastTailRaw.length)
          : normalizeMarkdownBlock(tailRaw)
        : "";
  const prefixBlocks =
    volatileBlocks.length > 0 ? [...mergedStable, ...volatileBlocks] : mergedStable;
  const nextBlocks = tailNorm
    ? [...prefixBlocks, tailNorm]
    : prefixBlocks.length > 0
      ? prefixBlocks
      : [""];

  const nextStableOffset = startOffset + newStableRelOffset;
  cache.rawSource = rawText;
  if (nextStableOffset !== cache.stableOffset || !canAppend) {
    cache.stableOffset = nextStableOffset;
    cache.stablePrefix = nextStableOffset > 0 ? rawText.slice(0, nextStableOffset) : "";
  }
  cache.stableBlocks = mergedStable;
  cache.lastTailRaw = tailRaw;
  cache.lastTailNormalized = tailNorm;
  cache.lastTailFence = volatileBlocks.length === 0 ? endFence : null;
  cache.lastCanAppend = canAppend;
  cache.blocks = nextBlocks;
  return nextBlocks;
}
