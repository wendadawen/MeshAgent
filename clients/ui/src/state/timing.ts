// 对话性能 TTFT / TPOT 计算与格式化：复用已有 genMs、genEstTokens 与事件时间戳，不伪造推理边界。

import type { TurnInference } from "../protocol";
import { estimateTokens, tokens, toolDuration } from "./format";
import type { Part, StreamSample, TurnEntry, TurnTimingData } from "./types";

/** 单轮协议最多保留的逐次推理步数上限（与协议 MAX_TURN_INFERENCES 一致）。 */
export const MAX_TURN_INFERENCES = 64;
/** 单次流式推算 TPOT / TPS 所需的最低输出令牌数。 */
const INFERENCE_MIN_OUTPUT_TOKENS = 2;
/** 单次流式推算 TPOT / TPS 所需的最低流式耗时（毫秒）。 */
const INFERENCE_MIN_STREAM_MS = 300;

/** 两个吐字增量块间隔超过该阈值时视为经历工具/审批空窗，不计入活跃生成耗时。 */
export const STREAM_GAP_MAX_MS = 2000;
/** 流式实时速度滑动窗口长度（毫秒）。 */
export const SPEED_WINDOW_MS = 2500;

export const EMPTY_TIMING: TurnTimingData = {
  firstOutputAt: null,
  firstOutputKind: null,
  firstEstTokens: 0,
  preBlocked: false,
  streamChunks: 0,
  totalEstTokens: 0,
};

export interface MetricValue {
  value: number | null;
  estimated: boolean;
  note: string;
}

export interface TurnTimingSummary {
  ttft: MetricValue & { kind: "think" | "text" | null };
  tpot: MetricValue;
}

export interface InferenceStepMetrics {
  index: number;
  model: string | null;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  streamMs: number | null;
  tpot: MetricValue;
  tps: number | null;
}

export interface TurnInferencesSummary {
  steps: InferenceStepMetrics[];
  capped: boolean;
}

export type TimeRange = [number, number];

export function mergeRanges(ranges: TimeRange[]): TimeRange[] {
  const valid = ranges.filter(([a, b]) => b > a).sort((x, y) => x[0] - y[0]);
  const out: TimeRange[] = [];
  for (const [start, end] of valid) {
    const prev = out[out.length - 1];
    if (prev && start <= prev[1]) prev[1] = Math.max(prev[1], end);
    else out.push([start, end]);
  }
  return out;
}

/** 增量记录有效流式块，复用既有 genMs / genEstTokens / 滑窗速率口径。 */
export function recordStreamTiming(
  turn: TurnEntry,
  ts: number,
  kind: "think" | "text",
  visibleDelta: string,
  hasNonWhitespace: boolean,
): Pick<TurnEntry, "genMs" | "genEstTokens" | "lastStreamAt" | "streamSamples" | "timing"> {
  const prev = turn.timing ?? EMPTY_TIMING;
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
  const samples: StreamSample[] = turn.streamSamples.filter((s) => s.ts >= ts - SPEED_WINDOW_MS);
  if (est > 0) samples.push({ ts, tokens: est });
  const isFirst = prev.firstOutputAt === null;
  return {
    genMs: turn.genMs + addMs,
    genEstTokens: turn.genEstTokens + (addMs > 0 ? est : 0),
    lastStreamAt: ts,
    streamSamples: samples,
    timing: {
      firstOutputAt: isFirst ? ts : prev.firstOutputAt,
      firstOutputKind: isFirst ? kind : prev.firstOutputKind,
      firstEstTokens: isFirst ? est : prev.firstEstTokens,
      preBlocked: prev.preBlocked,
      streamChunks: prev.streamChunks + 1,
      totalEstTokens: prev.totalEstTokens + est,
    },
  };
}

/** 仅在首输出尚未到达时标记前置工具/等待，避免跨页缝合误把中断后的片段当作连续流。 */
export function markPreBlocked(timing: TurnTimingData | undefined): TurnTimingData {
  const prev = timing ?? EMPTY_TIMING;
  return prev.firstOutputAt === null && !prev.preBlocked ? { ...prev, preBlocked: true } : prev;
}

/** 跨页合并计时：复用 older.lastStreamAt（中断已清零）补齐连续流式接缝。 */
export function mergeTurnTiming(
  older: TurnEntry,
  newer: TurnEntry,
): Pick<TurnEntry, "genMs" | "genEstTokens" | "timing"> {
  const olderT = older.timing ?? EMPTY_TIMING;
  const newerT = newer.timing ?? EMPTY_TIMING;
  const gap =
    older.lastStreamAt !== null && newerT.firstOutputAt !== null && !newerT.preBlocked
      ? newerT.firstOutputAt - older.lastStreamAt
      : null;
  const bridgeMs = gap !== null && gap > 0 && gap <= STREAM_GAP_MAX_MS ? gap : 0;
  const olderHasOutput = olderT.firstOutputAt !== null;
  return {
    genMs: older.genMs + newer.genMs + bridgeMs,
    genEstTokens:
      older.genEstTokens + newer.genEstTokens + (bridgeMs > 0 ? newerT.firstEstTokens : 0),
    timing: {
      firstOutputAt: olderHasOutput ? olderT.firstOutputAt : newerT.firstOutputAt,
      firstOutputKind: olderHasOutput ? olderT.firstOutputKind : newerT.firstOutputKind,
      firstEstTokens: olderHasOutput ? olderT.firstEstTokens : newerT.firstEstTokens,
      preBlocked: olderHasOutput
        ? olderT.preBlocked
        : olderT.preBlocked ||
          newerT.preBlocked ||
          older.parts.some(
            (p) =>
              p.kind === "tool" ||
              p.kind === "approval" ||
              p.kind === "question" ||
              p.kind === "steer",
          ),
      streamChunks: olderT.streamChunks + newerT.streamChunks,
      totalEstTokens: olderT.totalEstTokens + newerT.totalEstTokens,
    },
  };
}

function blockedBefore(parts: Part[], startTs: number, endTs: number) {
  const ranges: TimeRange[] = [];
  let hasBlock = false;
  for (const p of parts) {
    if (p.kind === "tool" && p.startedAt < endTs) {
      hasBlock = true;
      if (p.durationMs === null) return { blockedMs: 0, hasBlock: true, incomplete: true };
      ranges.push([Math.max(startTs, p.startedAt), Math.min(endTs, p.startedAt + p.durationMs)]);
    } else if ((p.kind === "approval" || p.kind === "question") && p.ts < endTs) {
      hasBlock = true;
      if (p.resolvedAt === null) return { blockedMs: 0, hasBlock: true, incomplete: true };
      ranges.push([Math.max(startTs, p.ts), Math.min(endTs, p.resolvedAt)]);
    } else if (p.kind === "steer" && p.ts < endTs) {
      hasBlock = true;
    }
  }
  const blockedMs = mergeRanges(ranges).reduce((acc, [a, b]) => acc + (b - a), 0);
  return { blockedMs, hasBlock, incomplete: false };
}

function calcTtft(turn: TurnEntry): TurnTimingSummary["ttft"] {
  const timing = turn.timing;
  if (turn.hasStart !== true) {
    return { value: null, estimated: false, kind: null, note: "缺少本轮起点" };
  }
  if (!timing || timing.firstOutputAt === null) {
    return {
      value: null,
      estimated: false,
      kind: null,
      note: turn.state === "live" ? "等待首输出" : "无有效流式输出",
    };
  }
  const rawMs = timing.firstOutputAt - turn.ts;
  if (!Number.isFinite(rawMs) || rawMs < 0) {
    return { value: null, estimated: false, kind: timing.firstOutputKind, note: "时间戳异常" };
  }

  const pre = blockedBefore(turn.parts, turn.ts, timing.firstOutputAt);
  if (pre.incomplete) {
    return { value: null, estimated: false, kind: timing.firstOutputKind, note: "前置等待未闭合" };
  }
  if (pre.hasBlock || timing.preBlocked) {
    const estMs = rawMs - pre.blockedMs;
    if (estMs < 0 || (!pre.hasBlock && timing.preBlocked)) {
      return { value: null, estimated: false, kind: timing.firstOutputKind, note: "前置耗时不全" };
    }
    return {
      value: estMs,
      estimated: true,
      kind: timing.firstOutputKind,
      note: "已扣前置工具/等待，属估计",
    };
  }

  const singleFlushed =
    turn.state !== "live" &&
    timing.streamChunks === 1 &&
    turn.finishedAt !== null &&
    turn.finishedAt >= timing.firstOutputAt &&
    turn.finishedAt - timing.firstOutputAt <= 50 &&
    rawMs >= 300 &&
    turn.durationMs >= 300 &&
    rawMs >= turn.durationMs * 0.9;
  if (singleFlushed) {
    return {
      value: rawMs,
      estimated: true,
      kind: timing.firstOutputKind,
      note: "单块输出，属估计",
    };
  }
  return {
    value: rawMs,
    estimated: false,
    kind: timing.firstOutputKind,
    note: timing.firstOutputKind === "think" ? "首思考观测" : "首正文观测",
  };
}

function calcTpot(turn: TurnEntry): MetricValue {
  const timing = turn.timing;
  if (!timing || timing.firstOutputAt === null) {
    return { value: null, estimated: false, note: "无有效流式输出" };
  }
  if (timing.streamChunks < 2 || turn.genMs < 300) {
    return { value: null, estimated: false, note: "缺少连续流式区间" };
  }

  const hasToolsOrSteer = turn.parts.some((p) => p.kind === "tool" || p.kind === "steer");
  // 完整且无工具/插话，且上报输出量与可见流式规模一致时，按上报输出量推算 TPOT。
  if (
    turn.state !== "live" &&
    turn.hasStart === true &&
    !hasToolsOrSteer &&
    turn.usage &&
    turn.usage.output_tokens >= 2 &&
    timing.totalEstTokens >= 4 &&
    turn.genEstTokens > 0
  ) {
    const ratio = turn.usage.output_tokens / timing.totalEstTokens;
    const coverage = turn.genEstTokens / timing.totalEstTokens;
    if (ratio >= 0.25 && ratio <= 4 && coverage >= 0.5) {
      const timedTokens = Math.min(
        turn.usage.output_tokens - 1,
        turn.usage.output_tokens * coverage,
      );
      const msPerToken = timedTokens >= 1 ? turn.genMs / timedTokens : 0;
      if (Number.isFinite(msPerToken) && msPerToken >= 0.5) {
        return { value: msPerToken, estimated: false, note: "流式区间与上报输出推算" };
      }
    }
  }

  if (turn.genMs >= 400 && turn.genEstTokens >= 4) {
    const msPerToken = turn.genMs / turn.genEstTokens;
    if (Number.isFinite(msPerToken) && msPerToken >= 0.5) {
      return { value: msPerToken, estimated: true, note: "流式区间估算" };
    }
  }
  return { value: null, estimated: false, note: "流式依据不足" };
}

export function calcTurnTiming(turn: TurnEntry): TurnTimingSummary {
  return { ttft: calcTtft(turn), tpot: calcTpot(turn) };
}

function safeTokenCount(n: number): number {
  return Number.isFinite(n) && n >= 0 ? n : 0;
}

function calcInferenceStep(inf: TurnInference, index: number): InferenceStepMetrics {
  const model = inf.model?.trim() ? inf.model.trim() : null;
  const inputTokens = safeTokenCount(inf.input_tokens);
  const outputTokens = safeTokenCount(inf.output_tokens);
  const cacheReadTokens = safeTokenCount(inf.cache_read_tokens);
  const cacheCreationTokens = safeTokenCount(inf.cache_creation_tokens);
  const streamMs =
    typeof inf.stream_ms === "number" && Number.isFinite(inf.stream_ms) && inf.stream_ms >= 0
      ? inf.stream_ms
      : null;

  let tpot: MetricValue;
  let tps: number | null = null;
  if (streamMs === null) {
    tpot = { value: null, estimated: false, note: "缺少流式耗时" };
  } else if (outputTokens < INFERENCE_MIN_OUTPUT_TOKENS) {
    tpot = { value: null, estimated: false, note: "输出不足 2 tok" };
  } else if (streamMs < INFERENCE_MIN_STREAM_MS) {
    tpot = { value: null, estimated: false, note: "流式耗时不足 300ms" };
  } else {
    const msPerToken = streamMs / (outputTokens - 1);
    if (Number.isFinite(msPerToken) && msPerToken > 0) {
      tpot = { value: msPerToken, estimated: true, note: "流式观测估算" };
      tps = 1000 / msPerToken;
    } else {
      tpot = { value: null, estimated: false, note: "流式依据不足" };
    }
  }

  return {
    index,
    model,
    inputTokens,
    outputTokens,
    cacheReadTokens,
    cacheCreationTokens,
    streamMs,
    tpot,
    tps,
  };
}

/** 仅依据原生上报的 TurnUsage.inferences 整理逐次推理指标；无边界时返回空列表。 */
export function calcTurnInferences(turn: TurnEntry): TurnInferencesSummary {
  const raw = turn.usage?.inferences;
  if (!raw?.length) return { steps: [], capped: false };
  const capped = raw.length >= MAX_TURN_INFERENCES;
  const steps = raw
    .slice(0, MAX_TURN_INFERENCES)
    .map((inf, idx) => calcInferenceStep(inf, idx + 1));
  return { steps, capped };
}

function formatMs(ms: number): string {
  return ms < 1000 ? `${Math.round(ms)}ms` : toolDuration(ms);
}

/** 复用既有 toolDuration 格式化延迟；小于 1s 保留毫秒。 */
export function formatTtft(ttft: TurnTimingSummary["ttft"]): string {
  if (ttft.value === null) return "未知";
  const text = formatMs(ttft.value);
  return ttft.estimated ? `~${text}` : text;
}

export function formatStreamMs(ms: number | null): string {
  return ms === null ? "未知" : formatMs(ms);
}

/** 单次输入令牌展示（缓存读/写为输入子集，标注「含」且绝不重复相加）。 */
export function formatInferenceInput(
  step: Pick<InferenceStepMetrics, "inputTokens" | "cacheReadTokens" | "cacheCreationTokens">,
): string {
  const cacheParts: string[] = [];
  if (step.cacheReadTokens > 0) cacheParts.push(`缓存读 ${tokens(step.cacheReadTokens)}`);
  if (step.cacheCreationTokens > 0) cacheParts.push(`缓存写 ${tokens(step.cacheCreationTokens)}`);
  const base = tokens(step.inputTokens);
  return cacheParts.length > 0 ? `${base}（含 ${cacheParts.join(" · ")}）` : base;
}

export function formatTpot(tpot: MetricValue): string {
  if (tpot.value === null) return "未知";
  const prefix = tpot.estimated ? "~" : "";
  if (tpot.value >= 1000) return `${prefix}${toolDuration(tpot.value)}/tok`;
  if (tpot.value < 0.1) return `${prefix}<0.1ms/tok`;
  return `${prefix}${tpot.value >= 10 ? Math.round(tpot.value) : tpot.value.toFixed(1)}ms/tok`;
}
