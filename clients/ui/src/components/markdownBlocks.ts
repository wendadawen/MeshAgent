// Markdown 流式增量分块与跨块风险探测：O(L) 扫描 `<details>`、围栏与块级公式，支持已定稿前缀缓存复用。

import {
  countPrecedingBackslashes,
  matchFenceOpen,
  normalizeMathDelimiters,
} from "./remarkSafeMath";

type MathBlockState = "none" | "dollar" | "bracket";

const DOLLAR_FENCE_RE = /^[ \t]*(?:>[ \t]?)*[ \t]*\$\$[ \t]*$/;
const INDENTED_CONTINUATION_RE = /^(?: {2,}|\t)/;
const THEMATIC_BREAK_RE = /^[ \t]{0,3}(?:(?:-[ \t]*){3,}|(?:\*[ \t]*){3,}|(?:_[ \t]*){3,})$/;
const LIST_ITEM_RE = /^[ \t]{0,3}(?:[-*+]|\d{1,9}[.)])(?:[ \t]+|$)/;
const MERMAID_FENCE_RE = /^[ \t]*(?:>[ \t]?)*[ \t]*(?:`{3,}|~{3,})[ \t]*mermaid(?:[ \t\r]|$)/i;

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
    // 块外跳过行内代码反引号，避免把 `` `\[` `` 误判为跨行公式起始。
    if (cur === "none" && ch === 96) {
      let ticks = 1;
      while (i + ticks < len && clean.charCodeAt(i + ticks) === 96) ticks += 1;
      const opener = "`".repeat(ticks);
      let close = clean.indexOf(opener, i + ticks);
      while (close !== -1) {
        const prevTick = close > 0 && clean.charCodeAt(close - 1) === 96;
        const nextTick = close + ticks < len && clean.charCodeAt(close + ticks) === 96;
        if (!prevTick && !nextTick) break;
        close = clean.indexOf(opener, close + 1);
      }
      i = close !== -1 ? close + ticks : i + ticks;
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

/** O(L) 统计一行里真实的 `<details>` 开闭次数（无 `<` 时快路径直接返回，零 `line.slice(i)` 分配）。 */
export function scanDetailsDepth(line: string, depth: number): number {
  if (!line.includes("<")) return depth;
  const lower = line.toLowerCase();
  const len = lower.length;
  let i = 0;
  while (i < len) {
    const nextTick = lower.indexOf("`", i);
    const nextLt = lower.indexOf("<", i);
    if (nextLt < 0) return depth;
    if (nextTick >= 0 && nextTick < nextLt) {
      let ticks = 1;
      while (nextTick + ticks < len && lower.charCodeAt(nextTick + ticks) === 96) ticks += 1;
      const opener = "`".repeat(ticks);
      const end = lower.indexOf(opener, nextTick + ticks);
      if (end < 0) return depth;
      i = end + ticks;
      continue;
    }
    if (lower.startsWith("<details", nextLt)) {
      const ch = lower.charCodeAt(nextLt + 8);
      if (ch === 32 || ch === 9 || ch === 62 || ch === 47) {
        depth += 1;
        i = nextLt + 8;
        continue;
      }
    } else if (lower.startsWith("</details", nextLt)) {
      let closeIdx = nextLt + 9;
      while (
        closeIdx < len &&
        (lower.charCodeAt(closeIdx) === 32 || lower.charCodeAt(closeIdx) === 9)
      ) {
        closeIdx += 1;
      }
      if (lower.charCodeAt(closeIdx) === 62) {
        depth = Math.max(0, depth - 1);
        i = closeIdx + 1;
        continue;
      }
    }
    i = nextLt + 1;
  }
  return depth;
}

/** 检测整篇文本是否含跨块链接/脚注定义、松散列表或缩进续段；命中时流式结束需收敛单树定稿。 */
const CROSS_BLOCK_DEF_RE = /^[ \t]{0,3}\[(?:\^[^\]]+|[^\]]+)\]:[ \t]*\S/m;
export function hasCrossBlockDefinitions(source: string): boolean {
  if (source.includes("]:") && CROSS_BLOCK_DEF_RE.test(source)) return true;
  const lines = source.split("\n");
  let fenceCloseRe: RegExp | null = null;
  let mathBlock: MathBlockState = "none";
  let detailsDepth = 0;
  let inList = false;
  let sawBlank = false;
  let hasContent = false;

  for (const line of lines) {
    const clean = line.replace(/\r$/, "");
    if (fenceCloseRe) {
      if (fenceCloseRe.test(clean)) fenceCloseRe = null;
      continue;
    }
    if (mathBlock !== "none") {
      mathBlock = advanceMathBlockState(clean, mathBlock);
      continue;
    }
    if (detailsDepth === 0 && clean.trim() === "") {
      if (hasContent) sawBlank = true;
      continue;
    }
    if (sawBlank) {
      if (shouldKeepAcrossBlank(clean, inList)) return true;
      inList = false;
    }
    const closeRe = matchFenceOpen(clean);
    if (closeRe) {
      fenceCloseRe = closeRe;
      inList = nextListContext(clean, inList, sawBlank);
      sawBlank = false;
      hasContent = true;
      continue;
    }
    mathBlock = advanceMathBlockState(clean, mathBlock);
    if (mathBlock !== "none") {
      inList = nextListContext(clean, inList, sawBlank);
      sawBlank = false;
      hasContent = true;
      continue;
    }
    detailsDepth = scanDetailsDepth(clean, detailsDepth);
    inList = nextListContext(clean, inList, sawBlank);
    sawBlank = false;
    hasContent = true;
  }
  return false;
}

/** 检测顶层是否存在真实 Mermaid 围栏块（用于判断流式结束时是否保留已挂载图表实例）。 */
export function hasMermaidBlock(source: string): boolean {
  if (!/mermaid/i.test(source)) return false;
  const lines = source.split("\n");
  let fenceCloseRe: RegExp | null = null;
  for (const line of lines) {
    const clean = line.replace(/\r$/, "");
    if (fenceCloseRe) {
      if (fenceCloseRe.test(clean)) fenceCloseRe = null;
      continue;
    }
    const closeRe = matchFenceOpen(clean);
    if (closeRe) {
      if (MERMAID_FENCE_RE.test(clean)) return true;
      fenceCloseRe = closeRe;
    }
  }
  return false;
}

/** 扫描文本并按顶层空行切分为独立块（完整保护围栏代码块、块级公式、`<details>` 及松散列表/缩进续段）。 */
function scanBlocksFrom(raw: string): string[] {
  const lines = raw.split("\n");
  const blocks: string[] = [];
  let buf: string[] = [];
  let pendingBlanks: string[] = [];
  let fenceCloseRe: RegExp | null = null;
  let mathBlock: MathBlockState = "none";
  let detailsDepth = 0;
  let bufInList = false;

  for (const line of lines) {
    const clean = line.replace(/\r$/, "");
    if (fenceCloseRe) {
      buf.push(line);
      if (fenceCloseRe.test(clean)) fenceCloseRe = null;
      continue;
    }
    if (mathBlock !== "none") {
      buf.push(line);
      mathBlock = advanceMathBlockState(clean, mathBlock);
      continue;
    }
    if (detailsDepth === 0 && clean.trim() === "") {
      if (buf.length > 0) pendingBlanks.push(line);
      continue;
    }
    const afterBlank = pendingBlanks.length > 0;
    if (afterBlank) {
      if (shouldKeepAcrossBlank(clean, bufInList)) {
        buf.push(...pendingBlanks);
      } else {
        blocks.push(buf.join("\n"));
        buf = [];
        bufInList = false;
      }
      pendingBlanks = [];
    }

    const closeRe = matchFenceOpen(clean);
    if (closeRe) {
      fenceCloseRe = closeRe;
      buf.push(line);
      bufInList = nextListContext(clean, bufInList, afterBlank);
      continue;
    }
    mathBlock = advanceMathBlockState(clean, mathBlock);
    if (mathBlock !== "none") {
      buf.push(line);
      bufInList = nextListContext(clean, bufInList, afterBlank);
      continue;
    }
    detailsDepth = scanDetailsDepth(clean, detailsDepth);
    buf.push(line);
    bufInList = nextListContext(clean, bufInList, afterBlank);
  }
  if (buf.length > 0) blocks.push(buf.join("\n"));
  return blocks.length > 0 ? blocks : [raw];
}

/** 流式分块器：按顶层空行切分独立块（保护围栏代码块、`$$`/`\[...\]` 公式块与 `<details>` 折叠块）。 */
export function splitStreamingBlocks(source: string): string[] {
  return scanBlocksFrom(source);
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
}

export function createStreamingBlockCache(): StreamingBlockCache {
  return {
    rawSource: "",
    stableOffset: 0,
    stableBlocks: [],
    blocks: [],
    lastTailRaw: "",
    lastTailNormalized: "",
  };
}

/**
 * 增量流式分块与公式预处理：
 * 仅对未定稿尾段重新切分和运行 `normalizeMathDelimiters`，已定稿块零重扫且保持字符串引用稳定。
 */
export function updateStreamingBlocks(cache: StreamingBlockCache, rawText: string): string[] {
  const canAppend =
    cache.rawSource.length > 0 &&
    rawText.length >= cache.stableOffset &&
    rawText.startsWith(cache.rawSource.slice(0, cache.stableOffset));

  const startOffset = canAppend ? cache.stableOffset : 0;
  const stableBlocks = canAppend ? cache.stableBlocks : [];
  const tailSlice = rawText.slice(startOffset);

  if (canAppend && tailSlice === cache.lastTailRaw && cache.blocks.length > 0) {
    cache.rawSource = rawText;
    return cache.blocks;
  }

  // 延迟空行切块确认至读到下一非空行：保护松散列表、缩进续段及单换行结尾分片。
  const lines = tailSlice.split("\n");
  const newlyStable: string[] = [];
  const volatileBlocks: string[] = [];
  let buf: string[] = [];
  let pendingBlanks: string[] = [];
  let pendingSplitEnd = 0;
  let fenceCloseRe: RegExp | null = null;
  let mathBlock: MathBlockState = "none";
  let detailsDepth = 0;
  let bufInList = false;
  let cursor = 0;
  let newStableRelOffset = 0;

  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx] ?? "";
    const clean = line.replace(/\r$/, "");
    const hasNewline = idx < lines.length - 1;
    const lineEnd = cursor + line.length + (hasNewline ? 1 : 0);
    if (fenceCloseRe) {
      buf.push(line);
      if (fenceCloseRe.test(clean)) fenceCloseRe = null;
      cursor = lineEnd;
      continue;
    }
    if (mathBlock !== "none") {
      buf.push(line);
      mathBlock = advanceMathBlockState(clean, mathBlock);
      cursor = lineEnd;
      continue;
    }
    if (detailsDepth === 0 && clean.trim() === "") {
      if (buf.length > 0) {
        pendingBlanks.push(line);
        if (hasNewline) pendingSplitEnd = lineEnd;
      } else if (hasNewline && volatileBlocks.length === 0) {
        newStableRelOffset = lineEnd;
      }
      cursor = lineEnd;
      continue;
    }

    const afterBlank = pendingBlanks.length > 0;
    if (afterBlank) {
      if (shouldKeepAcrossBlank(clean, bufInList)) {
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
        bufInList = false;
      }
      pendingBlanks = [];
      pendingSplitEnd = 0;
    }

    const closeRe = matchFenceOpen(clean);
    if (closeRe) {
      fenceCloseRe = closeRe;
      buf.push(line);
      bufInList = nextListContext(clean, bufInList, afterBlank);
      cursor = lineEnd;
      continue;
    }
    mathBlock = advanceMathBlockState(clean, mathBlock);
    if (mathBlock !== "none") {
      buf.push(line);
      bufInList = nextListContext(clean, bufInList, afterBlank);
      cursor = lineEnd;
      continue;
    }
    detailsDepth = scanDetailsDepth(clean, detailsDepth);
    buf.push(line);
    bufInList = nextListContext(clean, bufInList, afterBlank);
    cursor = lineEnd;
  }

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
  cache.blocks = nextBlocks;
  return nextBlocks;
}
