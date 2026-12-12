// 回合性能指标计算与格式化：基于已有事件流时间戳和轮次汇总，区分观测/推算/估算/未知。

import { estimateTokens } from "./format";
import type { FirstOutputKind, Part, StreamSample, TurnEntry, TurnTimingData } from "./types";

/** 两个吐字增量块间隔超过该阈值时视为经历工具/审批空窗，不计入活跃生成耗时。 */
export const STREAM_GAP_MAX_MS = 2000;
/** 流式实时速度滑动窗口长度（毫秒）。 */
export const SPEED_WINDOW_MS = 2500;

export const EMPTY_TIMING: TurnTimingData = {
  firstOutputAt: null,
  firstOutputKind: null,
  firstTextAt: null,
  lastOutputAt: null,
  firstOutputEstTokens: 0,
  interruptedBeforeFirstOutput: false,
  interruptedAfterLastOutput: false,
  streamChunks: 0,
  totalEstTokens: 0,
};

export interface TtftMetric {
  ms: number | null;
  quality: "observed" | "estimated" | "unknown";
  firstOutputKind: FirstOutputKind | null;
  firstTextMs: number | null;
  firstTextEstimated: boolean;
  note: string;
}

export interface TpotMetric {
  msPerToken: number | null;
  quality: "derived" | "estimated" | "unknown";
  streamMs: number;
  tokensUsed: number | null;
  note: string;
}

export interface TpsMetric {
  rate: number | null;
  quality: "derived" | "estimated" | "unknown";
}

export interface TurnDurations {
  totalMs: number;
  waitMs: number;
  toolExecMs: number;
  llmMs: number;
  streamMs: number;
  toolCount: number;
}

export interface TurnTimingSummary {
  ttft: TtftMetric;
  tpot: TpotMetric;
  tps: TpsMetric;
  durations: TurnDurations;
  streamChunks: number;
  totalEstTokens: number;
}

type TimeRange = [number, number];

function mergeRanges(ranges: TimeRange[]): TimeRange[] {
  const valid = ranges.filter(([a, b]) => b > a).sort((x, y) => x[0] - y[0]);
  const out: TimeRange[] = [];
  for (const [start, end] of valid) {
    const prev = out[out.length - 1];
    if (prev && start <= prev[1]) {
      prev[1] = Math.max(prev[1], end);
    } else {
      out.push([start, end]);
    }
  }
  return out;
}

function overlapMs(a: TimeRange[], b: TimeRange[]): number {
  let total = 0;
  let i = 0;
  let j = 0;
  while (i < a.length && j < b.length) {
    const ra = a[i];
    const rb = b[j];
    if (!ra || !rb) break;
    const lo = Math.max(ra[0], rb[0]);
    const hi = Math.min(ra[1], rb[1]);
    if (hi > lo) total += hi - lo;
    if (ra[1] < rb[1]) i += 1;
    else j += 1;
  }
  return total;
}

function sumRanges(ranges: TimeRange[]): number {
  return ranges.reduce((acc, [a, b]) => acc + (b - a), 0);
}

function isInterruptionPart(part: Part): boolean {
  return (
    part.kind === "tool" ||
    part.kind === "approval" ||
    part.kind === "question" ||
    part.kind === "steer"
  );
}

/** 折叠单条流式增量块，更新活跃生成耗时、滑窗样本与首/末输出锚点。 */
export function recordStreamTiming(
  turn: TurnEntry,
  ts: number,
  kind: FirstOutputKind,
  visibleDelta: string,
  hasNonWhitespace: boolean,
): Pick<TurnEntry, "genMs" | "genEstTokens" | "lastStreamAt" | "streamSamples" | "timing"> {
  const prev = turn.timing ?? EMPTY_TIMING;
  // 首个有效输出前忽略空白与纯控制前缀，避免空输出误标 TTFT。
  if (!visibleDelta || (prev.firstOutputAt === null && !hasNonWhitespace)) {
    return {
      genMs: turn.genMs,
      genEstTokens: turn.genEstTokens,
      lastStreamAt: turn.lastStreamAt,
      streamSamples: turn.streamSamples,
      timing: prev,
    };
  }
  const est = estimateTokens(visibleDelta);
  const deltaMs = turn.lastStreamAt !== null ? Math.max(0, ts - turn.lastStreamAt) : 0;
  const addMs = deltaMs > 0 && deltaMs <= STREAM_GAP_MAX_MS ? deltaMs : 0;
  const cutoff = ts - SPEED_WINDOW_MS;
  const samples: StreamSample[] = turn.streamSamples.filter((s) => s.ts >= cutoff);
  if (est > 0) samples.push({ ts, tokens: est });
  const isFirst = prev.firstOutputAt === null;
  const nextTiming: TurnTimingData = {
    firstOutputAt: isFirst ? ts : prev.firstOutputAt,
    firstOutputKind: isFirst ? kind : prev.firstOutputKind,
    firstTextAt:
      prev.firstTextAt === null && kind === "text" && hasNonWhitespace ? ts : prev.firstTextAt,
    lastOutputAt: ts,
    firstOutputEstTokens: isFirst ? est : prev.firstOutputEstTokens,
    interruptedBeforeFirstOutput: prev.interruptedBeforeFirstOutput,
    interruptedAfterLastOutput: false,
    streamChunks: prev.streamChunks + 1,
    totalEstTokens: prev.totalEstTokens + est,
  };
  return {
    genMs: turn.genMs + addMs,
    // 仅累计与活跃时间间隔对应的估算 token，避免首块/长停顿后的整块突推导致速率失真。
    genEstTokens: turn.genEstTokens + (addMs > 0 ? est : 0),
    lastStreamAt: ts,
    streamSamples: samples,
    timing: nextTiming,
  };
}

/** 记录工具/审批/提问/插话造成的流式中断，防止跨页缝合误连两段流式输出。 */
export function markStreamInterruption(timing: TurnTimingData | undefined): TurnTimingData {
  const prev = timing ?? EMPTY_TIMING;
  return {
    ...prev,
    interruptedBeforeFirstOutput:
      prev.firstOutputAt === null ? true : prev.interruptedBeforeFirstOutput,
    interruptedAfterLastOutput: prev.lastOutputAt !== null ? true : prev.interruptedAfterLastOutput,
  };
}

/** 无损缝合跨页切分回合的流式计时，并在无中断且间隔合法时补齐跨页接缝。 */
export function mergeTurnTiming(
  older: TurnEntry,
  newer: TurnEntry,
): Pick<TurnEntry, "genMs" | "genEstTokens" | "timing"> {
  const olderT = older.timing ?? EMPTY_TIMING;
  const newerT = newer.timing ?? EMPTY_TIMING;
  const seamGap =
    olderT.lastOutputAt !== null &&
    newerT.firstOutputAt !== null &&
    !olderT.interruptedAfterLastOutput &&
    !newerT.interruptedBeforeFirstOutput
      ? newerT.firstOutputAt - olderT.lastOutputAt
      : null;
  const bridgeMs = seamGap !== null && seamGap > 0 && seamGap <= STREAM_GAP_MAX_MS ? seamGap : 0;
  const bridgeTokens = bridgeMs > 0 ? newerT.firstOutputEstTokens : 0;
  const olderHasOutput = olderT.firstOutputAt !== null;
  const newerHasOutput = newerT.lastOutputAt !== null;
  return {
    genMs: older.genMs + newer.genMs + bridgeMs,
    genEstTokens: older.genEstTokens + newer.genEstTokens + bridgeTokens,
    timing: {
      firstOutputAt: olderHasOutput ? olderT.firstOutputAt : newerT.firstOutputAt,
      firstOutputKind: olderHasOutput ? olderT.firstOutputKind : newerT.firstOutputKind,
      firstTextAt: olderT.firstTextAt ?? newerT.firstTextAt,
      lastOutputAt: newerHasOutput ? newerT.lastOutputAt : olderT.lastOutputAt,
      firstOutputEstTokens: olderHasOutput
        ? olderT.firstOutputEstTokens
        : newerT.firstOutputEstTokens,
      interruptedBeforeFirstOutput: olderHasOutput
        ? olderT.interruptedBeforeFirstOutput
        : olderT.interruptedBeforeFirstOutput ||
          newerT.interruptedBeforeFirstOutput ||
          older.parts.some(isInterruptionPart),
      interruptedAfterLastOutput: newerHasOutput
        ? newerT.interruptedAfterLastOutput
        : olderT.interruptedAfterLastOutput ||
          newerT.interruptedBeforeFirstOutput ||
          newer.parts.some(isInterruptionPart),
      streamChunks: olderT.streamChunks + newerT.streamChunks,
      totalEstTokens: olderT.totalEstTokens + newerT.totalEstTokens,
    },
  };
}

/** 拆解本轮总耗时、工具执行耗时、人工等待与模型活跃耗时（并行工具合并且不重复扣审批等待）。 */
export function calcTurnDurations(turn: TurnEntry): TurnDurations {
  const toolRanges: TimeRange[] = [];
  const waitRanges: TimeRange[] = [];
  let toolCount = 0;
  for (const p of turn.parts) {
    if (p.kind === "tool") {
      toolCount += 1;
      if (p.durationMs !== null && p.durationMs > 0) {
        toolRanges.push([p.startedAt, p.startedAt + p.durationMs]);
      }
    } else if (
      (p.kind === "approval" || p.kind === "question") &&
      p.resolvedAt !== null &&
      p.resolvedAt > p.ts
    ) {
      waitRanges.push([p.ts, p.resolvedAt]);
    }
  }
  const mergedTools = mergeRanges(toolRanges);
  const mergedWaits = mergeRanges(waitRanges);
  const rawToolMs = sumRanges(mergedTools);
  const toolExecMs = Math.max(0, rawToolMs - overlapMs(mergedTools, mergedWaits));
  let llmMs = 0;
  if (turn.durationMs >= 300) {
    const candidate = turn.durationMs - toolExecMs;
    // 防止系统休眠或子代理并行工具耗时超出单调 `durationMs` 导致分母失真。
    llmMs = candidate >= 300 ? candidate : turn.durationMs;
  }
  return {
    totalMs: turn.durationMs,
    waitMs: turn.waitMs,
    toolExecMs,
    llmMs,
    streamMs: turn.genMs,
    toolCount,
  };
}

/** 计算本轮模型推理/生成耗时：从已扣人工等待的 `durationMs` 中再扣除并发合并后的工具执行时间。 */
export function calcTurnLlmMs(turn: TurnEntry): number {
  return calcTurnDurations(turn).llmMs;
}

/** 已完成回合生成速率：有驱动真实 `output_tokens` 时按模型耗时 `llmMs` 同口径计算，无 `usage` 时再退回流式估算。 */
export function calcFinishedTokRate(turn: TurnEntry): { rate: number; estimated: boolean } | null {
  if (turn.usage && turn.usage.output_tokens > 0) {
    const activeMs = calcTurnLlmMs(turn);
    if (activeMs < 300) return null;
    const rate = turn.usage.output_tokens / (activeMs / 1000);
    return rate > 0.2 ? { rate, estimated: false } : null;
  }
  if (turn.genEstTokens >= 4 && turn.genMs >= 400) {
    const rate = turn.genEstTokens / (turn.genMs / 1000);
    return rate > 0.2 ? { rate, estimated: true } : null;
  }
  return null;
}

/** 进行中实时吐字速率：剔除窗口起点首块未计时突推，仅以区间内增量 token 除以真实时间跨度。 */
export function calcLiveTokRate(turn: TurnEntry, now: number): number | null {
  const samples = turn.streamSamples;
  if (samples.length < 2) return null;
  const first = samples[0];
  const last = samples[samples.length - 1];
  if (!first || !last || now - last.ts > 3000) return null;
  const sampleSpanMs = last.ts - first.ts;
  if (sampleSpanMs < 400) return null;
  let sum = 0;
  for (let i = 1; i < samples.length; i += 1) {
    sum += samples[i]?.tokens ?? 0;
  }
  if (sum < 2) return null;
  const spanMs = Math.max(sampleSpanMs, now - first.ts);
  const rate = sum / (spanMs / 1000);
  return rate > 0.2 ? rate : null;
}

/** 汇总某时间点之前重叠合并后的工具与人工等待区间；若存在未闭合区间则返回 incomplete。 */
function collectBlockedBefore(
  parts: Part[],
  startTs: number,
  endTs: number,
): { blockedMs: number; hasBlock: boolean; incomplete: boolean } {
  const ranges: TimeRange[] = [];
  let hasBlock = false;
  for (const p of parts) {
    if (p.kind === "tool" && p.startedAt < endTs) {
      hasBlock = true;
      if (p.durationMs === null) return { blockedMs: 0, hasBlock: true, incomplete: true };
      const lo = Math.max(startTs, p.startedAt);
      const hi = Math.min(endTs, p.startedAt + p.durationMs);
      if (hi > lo) ranges.push([lo, hi]);
    } else if ((p.kind === "approval" || p.kind === "question") && p.ts < endTs) {
      hasBlock = true;
      if (p.resolvedAt === null) return { blockedMs: 0, hasBlock: true, incomplete: true };
      const lo = Math.max(startTs, p.ts);
      const hi = Math.min(endTs, p.resolvedAt);
      if (hi > lo) ranges.push([lo, hi]);
    } else if (p.kind === "steer" && p.ts < endTs) {
      hasBlock = true;
    }
  }
  return { blockedMs: sumRanges(mergeRanges(ranges)), hasBlock, incomplete: false };
}

function calcTtft(turn: TurnEntry): TtftMetric {
  const timing = turn.timing;
  if (turn.hasStart !== true) {
    return {
      ms: null,
      quality: "unknown",
      firstOutputKind: timing?.firstOutputKind ?? null,
      firstTextMs: null,
      firstTextEstimated: false,
      note: "缺少本轮起点（断线补回或尚未加载更早分页）",
    };
  }
  if (!timing || timing.firstOutputAt === null) {
    return {
      ms: null,
      quality: "unknown",
      firstOutputKind: null,
      firstTextMs: null,
      firstTextEstimated: false,
      note: turn.state === "live" ? "等待首次有效流式输出" : "本轮无有效流式输出",
    };
  }
  const rawMs = timing.firstOutputAt - turn.ts;
  if (!Number.isFinite(rawMs) || rawMs < 0) {
    return {
      ms: null,
      quality: "unknown",
      firstOutputKind: timing.firstOutputKind,
      firstTextMs: null,
      firstTextEstimated: false,
      note: "事件时间戳异常",
    };
  }

  let firstTextMs: number | null = null;
  let firstTextEstimated = false;
  if (
    timing.firstOutputKind === "think" &&
    timing.firstTextAt !== null &&
    timing.firstTextAt >= turn.ts
  ) {
    const preText = collectBlockedBefore(turn.parts, turn.ts, timing.firstTextAt);
    if (!preText.incomplete) {
      const candidate = timing.firstTextAt - turn.ts - preText.blockedMs;
      if (candidate >= 0) {
        firstTextMs = candidate;
        firstTextEstimated = preText.hasBlock;
      }
    }
  }

  const pre = collectBlockedBefore(turn.parts, turn.ts, timing.firstOutputAt);
  if (pre.incomplete) {
    return {
      ms: null,
      quality: "unknown",
      firstOutputKind: timing.firstOutputKind,
      firstTextMs,
      firstTextEstimated,
      note: "首输出前存在未闭合的工具或人工等待，无法剥离耗时",
    };
  }
  if (pre.hasBlock || timing.interruptedBeforeFirstOutput) {
    const estMs = rawMs - pre.blockedMs;
    if (estMs < 0 || (!pre.hasBlock && timing.interruptedBeforeFirstOutput)) {
      return {
        ms: null,
        quality: "unknown",
        firstOutputKind: timing.firstOutputKind,
        firstTextMs,
        firstTextEstimated,
        note: "首输出前等待耗时无法完整扣除",
      };
    }
    return {
      ms: estMs,
      quality: "estimated",
      firstOutputKind: timing.firstOutputKind,
      firstTextMs,
      firstTextEstimated,
      note: "首输出前含工具或人工等待，已扣除重叠等待，属估计值（非服务端实测）",
    };
  }

  const bufferedSingleChunk =
    turn.state !== "live" &&
    timing.streamChunks === 1 &&
    turn.finishedAt !== null &&
    turn.finishedAt >= timing.firstOutputAt &&
    turn.finishedAt - timing.firstOutputAt <= 50 &&
    rawMs >= 300 &&
    turn.durationMs >= 300 &&
    rawMs >= turn.durationMs * 0.9;
  if (bufferedSingleChunk) {
    return {
      ms: rawMs,
      quality: "estimated",
      firstOutputKind: timing.firstOutputKind,
      firstTextMs,
      firstTextEstimated,
      note: "仅收到单块输出且贴近回合结束，可能包含整段生成耗时，属估计值",
    };
  }

  return {
    ms: rawMs,
    quality: "observed",
    firstOutputKind: timing.firstOutputKind,
    firstTextMs,
    firstTextEstimated,
    note:
      timing.firstOutputKind === "think"
        ? "事件流观测：本轮开始至首个思考输出（非服务端实测）"
        : "事件流观测：本轮开始至首个正文输出（非服务端实测）",
  };
}

function calcTpot(turn: TurnEntry): TpotMetric {
  const timing = turn.timing;
  const streamMs = turn.genMs;
  if (!timing || timing.firstOutputAt === null) {
    return {
      msPerToken: null,
      quality: "unknown",
      streamMs: 0,
      tokensUsed: null,
      note: turn.state === "live" ? "等待连续流式输出区间" : "本轮无有效流式输出",
    };
  }
  if (timing.streamChunks < 2 || streamMs < 300) {
    return {
      msPerToken: null,
      quality: "unknown",
      streamMs,
      tokensUsed: null,
      note:
        timing.streamChunks < 2 ? "仅有单块输出，缺少流式间隔" : "连续流式区间不足 0.3s，缺少依据",
    };
  }

  const hasToolsOrSteer = turn.parts.some((p) => p.kind === "tool" || p.kind === "steer");
  // 仅当整轮完整且无工具/插话，且上报输出量与可见流式估算一致时，才用上报 output_tokens 推算 TPOT。
  if (
    turn.state !== "live" &&
    turn.hasStart === true &&
    !hasToolsOrSteer &&
    turn.usage !== null &&
    turn.usage.output_tokens >= 2 &&
    timing.totalEstTokens >= 4 &&
    turn.genEstTokens > 0
  ) {
    const estRatio = turn.usage.output_tokens / timing.totalEstTokens;
    const timedCoverage = turn.genEstTokens / timing.totalEstTokens;
    if (estRatio >= 0.25 && estRatio <= 4 && timedCoverage >= 0.5) {
      const timedTokens = Math.min(
        turn.usage.output_tokens - 1,
        turn.usage.output_tokens * timedCoverage,
      );
      if (timedTokens >= 1) {
        const msPerToken = streamMs / timedTokens;
        if (Number.isFinite(msPerToken) && msPerToken >= 0.5) {
          return {
            msPerToken,
            quality: "derived",
            streamMs,
            tokensUsed: Math.round(timedTokens),
            note: "有效流式区间与上报输出量推算（非服务端实测）",
          };
        }
      }
    }
  }

  if (streamMs >= 400 && turn.genEstTokens >= 4) {
    const msPerToken = streamMs / turn.genEstTokens;
    if (Number.isFinite(msPerToken) && msPerToken >= 0.5) {
      let note = "无服务端输出计数，按有效流式区间与估算增量计算";
      if (turn.hasStart !== true) {
        note = "基于已收到流式片段估算（缺少本轮起点）";
      } else if (hasToolsOrSteer) {
        note = "按有效流式区间与估算增量计算（未含未流式工具参数）";
      } else if (turn.usage && turn.usage.output_tokens > 0) {
        note = "上报输出量与可见流式区间不匹配，改按流式估算增量计算";
      }
      return {
        msPerToken,
        quality: "estimated",
        streamMs,
        tokensUsed: Math.round(turn.genEstTokens),
        note,
      };
    }
  }

  return {
    msPerToken: null,
    quality: "unknown",
    streamMs,
    tokensUsed: null,
    note: "有效流式输出量不足，缺少可靠依据",
  };
}

/** 汇总单轮可信性能指标：TTFT、TPOT、TPS 及耗时拆解。 */
export function calcTurnTiming(turn: TurnEntry): TurnTimingSummary {
  const durations = calcTurnDurations(turn);
  const finishedRate = turn.state === "live" ? null : calcFinishedTokRate(turn);
  const tps: TpsMetric = finishedRate
    ? { rate: finishedRate.rate, quality: finishedRate.estimated ? "estimated" : "derived" }
    : { rate: null, quality: "unknown" };
  return {
    ttft: calcTtft(turn),
    tpot: calcTpot(turn),
    tps,
    durations,
    streamChunks: turn.timing?.streamChunks ?? 0,
    totalEstTokens: turn.timing?.totalEstTokens ?? 0,
  };
}

/** 格式化毫秒延迟：「240ms / 1.2s / 1m 5s」 */
export function formatLatencyMs(ms: number): string {
  const clamped = Math.max(0, ms);
  if (clamped < 1000) return `${Math.round(clamped)}ms`;
  const s = clamped / 1000;
  return s < 60 ? `${s.toFixed(1)}s` : `${Math.floor(s / 60)}m ${Math.round(s % 60)}s`;
}

/** 格式化 TTFT：「240ms / ~1.2s / 未知」 */
export function formatTtft(ttft: TtftMetric): string {
  if (ttft.ms === null || ttft.quality === "unknown") return "未知";
  const text = formatLatencyMs(ttft.ms);
  return ttft.quality === "estimated" ? `~${text}` : text;
}

/** 格式化 TPOT：「20ms/tok / ~24ms/tok / 未知」 */
export function formatTpot(tpot: TpotMetric): string {
  if (tpot.msPerToken === null || tpot.quality === "unknown") return "未知";
  const prefix = tpot.quality === "estimated" ? "~" : "";
  const v = tpot.msPerToken;
  if (v >= 1000) return `${prefix}${(v / 1000).toFixed(1)}s/tok`;
  return `${prefix}${v >= 10 ? Math.round(v) : v.toFixed(1)}ms/tok`;
}
