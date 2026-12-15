// Markdown 流式增量分块与跨块风险探测：O(L) 扫描 `<details>`，支持已定稿前缀缓存复用。

import { matchFenceOpen, normalizeMathDelimiters } from "./remarkSafeMath";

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

/** 检测整篇文本是否包含跨块链接引用或脚注定义；无此类结构时结束流式可原地保留已定稿块。 */
const CROSS_BLOCK_DEF_RE = /^[ \t]{0,3}\[(?:\^[^\]]+|[^\]]+)\]:[ \t]*\S/m;
export function hasCrossBlockDefinitions(source: string): boolean {
  return source.includes("]:") && CROSS_BLOCK_DEF_RE.test(source);
}

/** 扫描从 startOffset 开始的文本并切分为独立块（最后一块可能仍在生长）。 */
function scanBlocksFrom(raw: string): string[] {
  const lines = raw.split("\n");
  const blocks: string[] = [];
  let buf: string[] = [];
  let fenceCloseRe: RegExp | null = null;
  let inMathBlock = false;
  let detailsDepth = 0;

  for (const line of lines) {
    if (fenceCloseRe) {
      buf.push(line);
      if (fenceCloseRe.test(line)) fenceCloseRe = null;
      continue;
    }
    const closeRe = matchFenceOpen(line);
    if (closeRe) {
      fenceCloseRe = closeRe;
      buf.push(line);
      continue;
    }
    if (/^[ \t]*\$\$[ \t]*$/.test(line)) {
      inMathBlock = !inMathBlock;
      buf.push(line);
      continue;
    }
    detailsDepth = scanDetailsDepth(line, detailsDepth);

    if (!inMathBlock && detailsDepth === 0 && line.trim() === "") {
      if (buf.length > 0) {
        blocks.push(buf.join("\n"));
        buf = [];
      }
      continue;
    }
    buf.push(line);
  }
  if (buf.length > 0) blocks.push(buf.join("\n"));
  return blocks.length > 0 ? blocks : [raw];
}

/** 流式分块器：按顶层空行切分独立块（保护围栏代码块、`$$` 公式块与 `<details>` 折叠块）。 */
export function splitStreamingBlocks(source: string): string[] {
  return scanBlocksFrom(source);
}

export interface StreamingBlockCache {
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

  // 在未定稿尾段内切出新的已定稿块；保留至少最后 1 个块为可变尾块，防换行后继续追加导致误定稿。
  const lines = tailSlice.split("\n");
  const newlyStable: string[] = [];
  let buf: string[] = [];
  let fenceCloseRe: RegExp | null = null;
  let inMathBlock = false;
  let detailsDepth = 0;
  let cursor = 0;
  let newStableRelOffset = 0;

  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx] ?? "";
    const lineEnd = cursor + line.length + (idx < lines.length - 1 ? 1 : 0);
    if (fenceCloseRe) {
      buf.push(line);
      if (fenceCloseRe.test(line)) fenceCloseRe = null;
      cursor = lineEnd;
      continue;
    }
    const closeRe = matchFenceOpen(line);
    if (closeRe) {
      fenceCloseRe = closeRe;
      buf.push(line);
      cursor = lineEnd;
      continue;
    }
    if (/^[ \t]*\$\$[ \t]*$/.test(line)) {
      inMathBlock = !inMathBlock;
      buf.push(line);
      cursor = lineEnd;
      continue;
    }
    detailsDepth = scanDetailsDepth(line, detailsDepth);

    if (!inMathBlock && detailsDepth === 0 && line.trim() === "") {
      if (buf.length > 0) {
        newlyStable.push(normalizeMathDelimiters(buf.join("\n")));
        buf = [];
      }
      newStableRelOffset = lineEnd;
      cursor = lineEnd;
      continue;
    }
    buf.push(line);
    cursor = lineEnd;
  }

  const tailRaw = buf.join("\n");
  const mergedStable = newlyStable.length > 0 ? [...stableBlocks, ...newlyStable] : stableBlocks;
  const tailNorm =
    tailRaw === cache.lastTailRaw && newlyStable.length === 0
      ? cache.lastTailNormalized
      : tailRaw
        ? normalizeMathDelimiters(tailRaw)
        : "";
  const nextBlocks = tailNorm
    ? [...mergedStable, tailNorm]
    : mergedStable.length > 0
      ? mergedStable
      : [""];

  cache.rawSource = rawText;
  cache.stableOffset = startOffset + newStableRelOffset;
  cache.stableBlocks = mergedStable;
  cache.lastTailRaw = tailRaw;
  cache.lastTailNormalized = tailNorm;
  cache.blocks = nextBlocks;
  return nextBlocks;
}
