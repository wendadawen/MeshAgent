// Markdown 流式增量分块与跨块风险探测：单源行状态机 O(L) 扫描围栏、块级公式与 `<details>`，支持已定稿前缀缓存复用。

import {
  countPrecedingBackslashes,
  matchFenceOpen,
  normalizeMathDelimiters,
  scanInlineCodeSpan,
} from "./remarkSafeMath";

type MathBlockState = "none" | "dollar" | "bracket";

const DOLLAR_FENCE_RE = /^[ \t]*(?:>[ \t]*)*\$\$[ \t]*$/;
const INDENTED_CONTINUATION_RE = /^(?: {2,}|\t)/;
const THEMATIC_BREAK_RE = /^[ \t]{0,3}(?:(?:-[ \t]*){3,}|(?:\*[ \t]*){3,}|(?:_[ \t]*){3,})$/;
const LIST_ITEM_RE = /^[ \t]{0,3}(?:[-*+]|\d{1,9}[.)])(?:[ \t]+|$)/;
const CROSS_BLOCK_DEF_LINE_RE = /^[ \t]{0,3}\[(?:\^[^\]]+|[^\]]+)\]:/;

function isListItemLine(clean: string): boolean {
  return !THEMATIC_BREAK_RE.test(clean) && LIST_ITEM_RE.test(clean);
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

/** 扫描单行在非行内代码区域的块级公式开闭状态（兼容 `$$`、引用内 `> $$` 与跨行 `\[...\]`）。 */
function advanceMathBlockState(clean: string, state: MathBlockState): MathBlockState {
  if (state === "dollar") return DOLLAR_FENCE_RE.test(clean) ? "none" : "dollar";
  if (state === "none" && DOLLAR_FENCE_RE.test(clean)) return "dollar";
  if (!clean.includes("\\[") && !clean.includes("\\]")) return state;

  let cur: MathBlockState = state;
  const len = clean.length;
  let i = 0;
  while (i < len) {
    const ch = clean.charCodeAt(i);
    // 块外复用单源反引号扫描器跳过行内代码，避免把 `` `\[` `` 误判为跨行公式起始。
    if (cur === "none" && ch === 96) {
      const { ticks, closeEnd } = scanInlineCodeSpan(clean, i);
      i = closeEnd !== -1 ? closeEnd : i + ticks;
      continue;
    }
    if (ch === 92 && i + 1 < len && countPrecedingBackslashes(clean, i) % 2 === 0) {
      const next = clean.charCodeAt(i + 1);
      if (cur === "none" && next === 91) {
        cur = "bracket";
        i += 2;
        continue;
      }
      if (cur === "bracket" && next === 93) {
        cur = "none";
        i += 2;
        continue;
      }
    }
    i += 1;
  }
  return cur;
}

interface DetailsScanState {
  depth: number;
  inOpenTag: boolean;
  quote: number;
  lastNonSpace: number;
}

function isTagSpace(ch: number): boolean {
  return ch === 32 || ch === 9 || ch === 10 || ch === 13;
}

/** 在 `<details ...>` 未闭合起始标签内推进至闭合 `>`，精确识别自闭合 `/>` 与跨行属性边界。 */
function consumeDetailsOpenTag(lower: string, from: number, state: DetailsScanState): number {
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
      // `<details/>` / `<details open />` 为自闭合标签，不得增加嵌套深度。
      if (state.lastNonSpace !== 47) state.depth += 1;
      state.inOpenTag = false;
      state.quote = 0;
      state.lastNonSpace = 0;
      return i + 1;
    }
    if (!isTagSpace(ch)) state.lastNonSpace = ch;
  }
  return len;
}

function scanDetailsLine(line: string, state: DetailsScanState): void {
  if (!state.inOpenTag && !line.includes("<")) return;
  const lower = line.toLowerCase();
  const len = lower.length;
  let i = 0;
  if (state.inOpenTag) {
    i = consumeDetailsOpenTag(lower, 0, state);
    if (i >= len) return;
  }
  while (i < len) {
    const nextTick = lower.indexOf("`", i);
    const nextLt = lower.indexOf("<", i);
    if (nextLt < 0) return;
    if (nextTick >= 0 && nextTick < nextLt) {
      const { ticks, closeEnd } = scanInlineCodeSpan(lower, nextTick);
      i = closeEnd !== -1 ? closeEnd : nextTick + ticks;
      continue;
    }
    if (lower.startsWith("<details", nextLt)) {
      const after = nextLt + 8;
      const ch = after < len ? lower.charCodeAt(after) : -1;
      if (after === len || isTagSpace(ch) || ch === 62 || ch === 47) {
        state.inOpenTag = true;
        state.quote = 0;
        state.lastNonSpace = 0;
        i = consumeDetailsOpenTag(lower, after, state);
        continue;
      }
    } else if (lower.startsWith("</details", nextLt)) {
      let closeIdx = nextLt + 9;
      while (closeIdx < len && isTagSpace(lower.charCodeAt(closeIdx))) closeIdx += 1;
      if (closeIdx < len && lower.charCodeAt(closeIdx) === 62) {
        state.depth = Math.max(0, state.depth - 1);
        i = closeIdx + 1;
        continue;
      }
    }
    i = nextLt + 1;
  }
}

/** O(L) 统计一行里真实的 `<details>` 开闭深度（忽略自闭合 `<details/>` 与行内反引号）。 */
export function scanDetailsDepth(line: string, depth: number): number {
  const state: DetailsScanState = { depth, inOpenTag: false, quote: 0, lastNonSpace: 0 };
  scanDetailsLine(line, state);
  return state.depth;
}

interface LineWalkCallbacks {
  onLine?: (line: string, lineEnd: number, hasNewline: boolean) => void;
  onBlank?: (line: string, lineEnd: number, hasNewline: boolean, seenContent: boolean) => void;
  /** 顶层非空行出现在空行之后时触发；返回 `true` 提前中止整篇扫描。 */
  onAfterBlank?: (keep: boolean, lineEnd: number, hasNewline: boolean) => boolean | void;
  /** 顶层普通正文行（非围栏/块公式内部）；返回 `true` 提前中止整篇扫描。 */
  onTopContent?: (clean: string) => boolean | void;
}

/** 单源顶层行状态机：统一驱动跨块定义检测、整篇分块与流式增量分块，消除 3 份重复扫描逻辑。 */
function walkMarkdownLines(text: string, callbacks: LineWalkCallbacks): void {
  const lines = text.split("\n");
  let fenceCloseRe: RegExp | null = null;
  let mathBlock: MathBlockState = "none";
  const details: DetailsScanState = { depth: 0, inOpenTag: false, quote: 0, lastNonSpace: 0 };
  let inList = false;
  let seenContent = false;
  let hasPendingBlank = false;
  let cursor = 0;

  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx] ?? "";
    const clean = line.replace(/\r$/, "");
    const hasNewline = idx < lines.length - 1;
    const lineEnd = cursor + line.length + (hasNewline ? 1 : 0);
    cursor = lineEnd;

    if (fenceCloseRe) {
      callbacks.onLine?.(line, lineEnd, hasNewline);
      if (fenceCloseRe.test(clean)) fenceCloseRe = null;
      continue;
    }
    if (mathBlock !== "none") {
      callbacks.onLine?.(line, lineEnd, hasNewline);
      mathBlock = advanceMathBlockState(clean, mathBlock);
      continue;
    }
    if (details.depth === 0 && !details.inOpenTag && clean.trim() === "") {
      callbacks.onBlank?.(line, lineEnd, hasNewline, seenContent);
      if (seenContent) hasPendingBlank = true;
      continue;
    }

    const afterBlank = hasPendingBlank;
    if (afterBlank) {
      const keep = shouldKeepAcrossBlank(clean, inList);
      hasPendingBlank = false;
      if (!keep) inList = false;
      if (callbacks.onAfterBlank?.(keep, lineEnd, hasNewline) === true) return;
    }

    const closeRe = matchFenceOpen(clean);
    if (closeRe) {
      fenceCloseRe = closeRe;
      inList = nextListContext(clean, inList, afterBlank);
      seenContent = true;
      callbacks.onLine?.(line, lineEnd, hasNewline);
      continue;
    }
    const nextMath = advanceMathBlockState(clean, "none");
    if (nextMath !== "none") {
      mathBlock = nextMath;
      inList = nextListContext(clean, inList, afterBlank);
      seenContent = true;
      callbacks.onLine?.(line, lineEnd, hasNewline);
      continue;
    }

    if (callbacks.onTopContent?.(clean) === true) return;
    scanDetailsLine(clean, details);
    inList = nextListContext(clean, inList, afterBlank);
    seenContent = true;
    callbacks.onLine?.(line, lineEnd, hasNewline);
  }
}

/** 检测整篇文本是否含跨块链接/脚注定义（跳过围栏代码块）、松散列表或缩进续段；命中时流式结束需收敛单树定稿。 */
export function hasCrossBlockDefinitions(source: string): boolean {
  let found = false;
  walkMarkdownLines(source, {
    onAfterBlank: (keep) => {
      if (keep) {
        found = true;
        return true;
      }
      return undefined;
    },
    onTopContent: (clean) => {
      if (clean.includes("]:") && CROSS_BLOCK_DEF_LINE_RE.test(clean)) {
        found = true;
        return true;
      }
      return undefined;
    },
  });
  return found;
}

/** 流式分块器：按顶层空行切分独立块（保护围栏代码块、`$$`/`\[...\]` 公式块、`<details>` 及松散列表/缩进续段）。 */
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
  /** 已定稿前缀在原始 `text` 中的字符偏移（不含后续正在生长的尾块）。 */
  stableOffset: number;
  /** 已完成规范化且不会再变的稳定块数组。 */
  stableBlocks: string[];
  /** 当前输出块列表（稳定块引用不变，仅末尾块随流式生长）。 */
  blocks: string[];
  /** 上次归一化后的尾块文本（无变化时直接复用）。 */
  lastTailRaw: string;
  lastTailNormalized: string;
  /** 最近一次更新是否命中纯前缀追加（非重写）。 */
  lastCanAppend: boolean;
}

export function createStreamingBlockCache(): StreamingBlockCache {
  return {
    rawSource: "",
    stableOffset: 0,
    stableBlocks: [],
    blocks: [],
    lastTailRaw: "",
    lastTailNormalized: "",
    lastCanAppend: false,
  };
}

/** 零分配前缀相等校验，避免流式热路径每次调用 `.slice(0, stableOffset)` 分配大串。 */
function samePrefix(a: string, b: string, len: number): boolean {
  if (len <= 0) return true;
  if (a.length < len || b.length < len) return false;
  if (a === b) return true;
  for (let i = len - 1; i >= 0; i -= 1) {
    if (a.charCodeAt(i) !== b.charCodeAt(i)) return false;
  }
  return true;
}

/**
 * 增量流式分块与公式预处理：
 * 仅对未定稿尾段重新切分和运行 `normalizeMathDelimiters`，已定稿块零重扫且保持字符串引用稳定。
 */
export function updateStreamingBlocks(cache: StreamingBlockCache, rawText: string): string[] {
  const canAppend =
    cache.rawSource.length > 0 &&
    rawText.length >= cache.stableOffset &&
    samePrefix(rawText, cache.rawSource, cache.stableOffset);

  const startOffset = canAppend ? cache.stableOffset : 0;
  const stableBlocks = canAppend ? cache.stableBlocks : [];
  const tailSlice = rawText.slice(startOffset);

  if (canAppend && tailSlice === cache.lastTailRaw && cache.blocks.length > 0) {
    cache.rawSource = rawText;
    cache.lastCanAppend = true;
    return cache.blocks;
  }

  // 延迟空行切块确认至读到下一非空行：保护松散列表、缩进续段及单换行结尾分片。
  const newlyStable: string[] = [];
  const volatileBlocks: string[] = [];
  let buf: string[] = [];
  let pendingBlanks: string[] = [];
  let pendingSplitEnd = 0;
  let newStableRelOffset = 0;

  walkMarkdownLines(tailSlice, {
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
        const finalized = normalizeMathDelimiters(buf.join("\n"));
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
        ? normalizeMathDelimiters(tailRaw)
        : "";
  const prefixBlocks =
    volatileBlocks.length > 0 ? [...mergedStable, ...volatileBlocks] : mergedStable;
  const nextBlocks = tailNorm
    ? [...prefixBlocks, tailNorm]
    : prefixBlocks.length > 0
      ? prefixBlocks
      : [""];

  cache.rawSource = rawText;
  cache.stableOffset = startOffset + newStableRelOffset;
  cache.stableBlocks = mergedStable;
  cache.lastTailRaw = tailRaw;
  cache.lastTailNormalized = tailNorm;
  cache.lastCanAppend = canAppend;
  cache.blocks = nextBlocks;
  return nextBlocks;
}
