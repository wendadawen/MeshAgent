// 对话性能 TTFT / TPS 计算与格式化：复用已有 genMs、genEstTokens 与事件时间戳，不伪造推理边界。

import type { TurnInference } from "../protocol";
import { estimateTokens, toolDuration } from "./format";
import type { Part, StreamSample, TurnEntry, TurnTimingData } from "./types";

/** 单轮协议最多保留的逐次推理步数上限（与协议 MAX_TURN_INFERENCES 一致）。 */
export const MAX_TURN_INFERENCES = 64;
/** 单次流式推算 TPS 所需的最低输出令牌数。 */
const INFERENCE_MIN_OUTPUT_TOKENS = 2;
/** 单次流式推算 TPS 所需的最低流式耗时（毫秒）。 */
const INFERENCE_MIN_STREAM_MS = 300;

/** 两个吐字增量块间隔超过该阈值时视为经历工具/审批空窗，不计入活跃生成耗时。 */
export const STREAM_GAP_MAX_MS = 2000;
/** 流式实时速度滑动窗口长度（毫秒）。 */
export const SPEED_WINDOW_MS = 2500;

export const EMPTY_TIMING: TurnTimingData = {
  firstOutputAt: null,
  firstEstTokens: 0,
  preBlocked: false,
  streamChunks: 0,
};

export interface MetricValue {
  value: number | null;
  estimated: boolean;
}

export interface TurnTimingSummary {
  ttft: MetricValue;
}

export interface InferenceStepMetrics {
  index: number;
  model: string | null;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  streamMs: number | null;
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
      firstEstTokens: isFirst ? est : prev.firstEstTokens,
      preBlocked: prev.preBlocked,
      streamChunks: prev.streamChunks + 1,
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
    },
  };
}

function hasBlockBefore(parts: Part[], endTs: number): boolean {
  return parts.some(
    (p) =>
      (p.kind === "tool" && p.startedAt < endTs) ||
      ((p.kind === "approval" || p.kind === "question" || p.kind === "steer") && p.ts < endTs),
  );
}

function calcTtft(turn: TurnEntry): MetricValue {
  const timing = turn.timing;
  if (turn.hasStart !== true || !timing || timing.firstOutputAt === null) {
    return { value: null, estimated: false };
  }
  const rawMs = timing.firstOutputAt - turn.ts;
  if (!Number.isFinite(rawMs) || rawMs < 0) {
    return { value: null, estimated: false };
  }

  // 首步先触发工具/审批/提问/插话时，后续可见文本已属后继推理轮次，首字延迟不可观测。
  if (timing.preBlocked || hasBlockBefore(turn.parts, timing.firstOutputAt)) {
    return { value: null, estimated: false };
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
  return { value: rawMs, estimated: singleFlushed };
}

export function calcTurnTiming(turn: TurnEntry): TurnTimingSummary {
  return { ttft: calcTtft(turn) };
}

function safeTokenCount(n: number): number {
  return Number.isFinite(n) && n >= 0 ? n : 0;
}

/** 统一原生推理 TPS 口径（与整轮汇总一致：`outputTokens / (streamMs / 1000)`）。 */
export function calcInferenceTps(outputTokens: number, streamMs: number | null): number | null {
  if (
    streamMs === null ||
    !Number.isFinite(streamMs) ||
    outputTokens < INFERENCE_MIN_OUTPUT_TOKENS ||
    streamMs < INFERENCE_MIN_STREAM_MS
  ) {
    return null;
  }
  const rate = outputTokens / (streamMs / 1000);
  return Number.isFinite(rate) && rate > 0.2 ? rate : null;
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
  const tps = calcInferenceTps(outputTokens, streamMs);

  return {
    index,
    model,
    inputTokens,
    outputTokens,
    cacheReadTokens,
    cacheCreationTokens,
    streamMs,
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
export function formatTtft(ttft: MetricValue): string {
  if (ttft.value === null) return "未知";
  const text = formatMs(ttft.value);
  return ttft.estimated ? `~${text}` : text;
}

export function formatStreamMs(ms: number | null): string {
  return ms === null ? "未知" : formatMs(ms);
}
