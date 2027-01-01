// 对话性能 TTFT / TPS 计算与格式化：复用已有 genMs、genEstTokens 与事件时间戳，不伪造推理边界。

import type { TurnInference } from "../protocol";
import { estimateTokens, toolDuration } from "../lib/format";
import type { Part, StreamSample, TurnEntry, TurnTimingData } from "./types";

/** 单轮协议最多保留的逐次推理步数上限（与协议 MAX_TURN_INFERENCES 一致）。 */
export const MAX_TURN_INFERENCES = 64;
/** 单次流式推算 TPS 所需的最低输出令牌数。 */
const INFERENCE_MIN_OUTPUT_TOKENS = 2;
/** 单次流式推算 TPS 所需的最低流式耗时（毫秒）。 */
const INFERENCE_MIN_STREAM_MS = 300;

/** 两个吐字增量块间隔超过该阈值时视为经历工具/审批空窗，不计入活跃生成耗时。 */
const STREAM_GAP_MAX_MS = 2000;
/** 流式实时速度滑动窗口长度（毫秒）。 */
const SPEED_WINDOW_MS = 2500;

export const EMPTY_TIMING: TurnTimingData = {
  firstOutputAt: null,
  firstEstTokens: 0,
  preBlocked: false,
  streamChunks: 0,
};

interface MetricValue {
  value: number | null;
  estimated: boolean;
}

interface TurnTimingSummary {
  ttft: MetricValue;
}

interface InferenceStepMetrics {
  index: number;
  model: string | null;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  streamMs: number | null;
  tps: number | null;
}

interface TurnInferencesSummary {
  total: number;
  steps: InferenceStepMetrics[];
  capped: boolean;
}

type TimeRange = [number, number];

function mergeRanges(ranges: TimeRange[]): TimeRange[] {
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
  owned?: StreamSample[],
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
  const clockBackward = turn.lastStreamAt !== null && ts < turn.lastStreamAt;
  const deltaMs = turn.lastStreamAt !== null && !clockBackward ? ts - turn.lastStreamAt : 0;
  // 同毫秒突发块（deltaMs === 0）仍属活跃生成流，需累计估算 token；时钟回拨则重置滑窗防未来时间戳卡死。
  const inBurst = turn.lastStreamAt !== null && !clockBackward && deltaMs <= STREAM_GAP_MAX_MS;
  const addMs = inBurst && deltaMs > 0 ? deltaMs : 0;
  const addTokens = inBurst ? est : 0;
  const prior = turn.streamSamples;
  const hasFutureSample = prior.length > 0 && prior[prior.length - 1]!.ts > ts;
  let samples: StreamSample[];
  if (clockBackward || hasFutureSample) {
    samples = prior === owned ? prior : [];
    samples.length = 0;
  } else {
    let from = 0;
    while (from < prior.length && prior[from]!.ts < ts - SPEED_WINDOW_MS) from++;
    samples = prior === owned ? prior : prior.slice(from);
    if (samples === prior && from) samples.splice(0, from);
  }
  if (est > 0) samples.push({ ts, tokens: est });
  const isFirst = prev.firstOutputAt === null;
  return {
    genMs: turn.genMs + addMs,
    genEstTokens: turn.genEstTokens + addTokens,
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

/** 按事件顺序判定首个可见输出前是否存在工具/等待/插话，避免系统时钟回拨误杀 TTFT。 */
function hasBlockBeforeFirstOutput(parts: Part[]): boolean {
  for (const p of parts) {
    if (p.kind === "tool" || p.kind === "approval" || p.kind === "question" || p.kind === "steer") {
      return true;
    }
    if ((p.kind === "text" || p.kind === "think") && /\S/.test(p.text)) {
      return false;
    }
  }
  return false;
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
  if (timing.preBlocked || hasBlockBeforeFirstOutput(turn.parts)) {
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
function calcInferenceTps(outputTokens: number, streamMs: number | null): number | null {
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
  if (!raw?.length) return { steps: [], total: 0, capped: false };
  const total = turn.usage?.inference_totals?.steps ?? raw.length;
  const steps = raw
    .slice(0, MAX_TURN_INFERENCES)
    .map((inf, idx) => calcInferenceStep(inf, idx + 1));
  return { steps, total, capped: total > steps.length };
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

/** 计算本轮模型推理/生成耗时：从已扣人工等待的 `durationMs` 中再扣除并发合并后的工具执行时间（不重复扣审批等待）。 */
export function calcTurnLlmMs(turn: TurnEntry): number {
  if (!Number.isFinite(turn.durationMs) || turn.durationMs < 300) return 0;
  const toolRanges: TimeRange[] = [];
  const waitRanges: TimeRange[] = [];
  for (const p of turn.parts) {
    if (p.kind === "tool" && p.durationMs !== null && p.durationMs > 0) {
      toolRanges.push([p.startedAt, p.startedAt + p.durationMs]);
    } else if (
      turn.waitMs > 0 &&
      (p.kind === "approval" || (p.kind === "question" && !p.deferred)) &&
      p.resolvedAt !== null &&
      p.resolvedAt > p.ts
    ) {
      waitRanges.push([p.ts, p.resolvedAt]);
    }
  }
  const mergedTools = mergeRanges(toolRanges);
  const mergedWaits = mergeRanges(waitRanges);
  const rawToolMs = mergedTools.reduce((acc, [a, b]) => acc + (b - a), 0);
  const toolExecMs = Math.max(0, rawToolMs - overlapMs(mergedTools, mergedWaits));
  const llmMs = turn.durationMs - toolExecMs;
  // 防止系统休眠或子代理并行工具耗时超出单调 `durationMs` 导致分母失真。
  return llmMs >= 300 ? llmMs : turn.durationMs;
}

/**
 * 已完成回合生成速率（TPS）：
 * 1. 驱动完整上报逐次推理流式耗时（如 Claude `message_start -> message_stop`）时，
 *    直接用各步纯解码输出与耗时求和，天然剔除每步首字等待与工具耗时；
 * 2. 仅有整轮 `usage.output_tokens` 时，在扣除工具耗时后的模型耗时上，进一步扣除精确观测到的首步 TTFT；
 * 3. 无 `usage` 时退回流式文本估算。
 */
export function calcFinishedTokRate(turn: TurnEntry): { rate: number; estimated: boolean } | null {
  // 明细截断后只能用完整主会话观测，不能把子代理的输出计入分子。
  const totals = turn.usage?.inference_totals;
  const inferences = totals ? [totals] : turn.usage?.inferences;
  if (inferences && inferences.length > 0) {
    let validOut = 0;
    let validMs = 0;
    let allTimed = true;
    for (const inf of inferences) {
      const hasValidOut = Number.isFinite(inf.output_tokens) && inf.output_tokens > 0;
      if (
        hasValidOut &&
        typeof inf.stream_ms === "number" &&
        Number.isFinite(inf.stream_ms) &&
        inf.stream_ms > 0
      ) {
        validOut += inf.output_tokens;
        validMs += inf.stream_ms;
      } else if (hasValidOut) {
        allTimed = false;
      }
    }
    // 若 inferences 仅含 output_tokens === 0、耗时过短或溢出 Infinity，回退读取整轮 usage.output_tokens。
    if (allTimed && validOut > 0 && validMs >= 300) {
      const rate = calcInferenceTps(validOut, validMs);
      if (rate !== null) return { rate, estimated: false };
    }
  }
  if (turn.usage && Number.isFinite(turn.usage.output_tokens) && turn.usage.output_tokens > 0) {
    const llmMs = calcTurnLlmMs(turn);
    if (!Number.isFinite(llmMs) || llmMs < 300) return null;
    const { ttft } = calcTurnTiming(turn);
    const decodeMs =
      ttft.value !== null && !ttft.estimated && ttft.value > 0 && llmMs - ttft.value >= 300
        ? llmMs - ttft.value
        : llmMs;
    const rate = turn.usage.output_tokens / (decodeMs / 1000);
    return Number.isFinite(rate) && rate > 0.2 ? { rate, estimated: !!totals } : null;
  }
  if (
    Number.isFinite(turn.genEstTokens) &&
    Number.isFinite(turn.genMs) &&
    turn.genEstTokens >= 4 &&
    turn.genMs >= 400
  ) {
    const rate = turn.genEstTokens / (turn.genMs / 1000);
    return Number.isFinite(rate) && rate > 0.2 ? { rate, estimated: true } : null;
  }
  return null;
}

/** 进行中实时吐字速率：剔除窗口起点首块未计时突推，仅以最后单调段内的增量 token 除以真实时间跨度。 */
export function calcLiveTokRate(turn: TurnEntry, now: number): number | null {
  const samples = turn.streamSamples;
  if (!Number.isFinite(now) || samples.length < 2) return null;
  const last = samples[samples.length - 1];
  if (!last || !Number.isFinite(last.ts) || now - last.ts > 3000 || last.ts > now + 1000) {
    return null;
  }
  // 历史样本若残留时钟回拨产生的未来时间戳，仅取尾部最后一次单调上升且在窗口内的段。
  let startIdx = 0;
  for (let i = samples.length - 1; i > 0; i -= 1) {
    const prev = samples[i - 1]!;
    const cur = samples[i]!;
    if (!Number.isFinite(prev.ts) || prev.ts > cur.ts || now - prev.ts > SPEED_WINDOW_MS + 3000) {
      startIdx = i;
      break;
    }
  }
  if (samples.length - startIdx < 2) return null;
  const first = samples[startIdx]!;
  const sampleSpanMs = last.ts - first.ts;
  if (sampleSpanMs < 400) return null;
  let sum = 0;
  for (let i = startIdx + 1; i < samples.length; i += 1) {
    const tok = samples[i]?.tokens ?? 0;
    if (Number.isFinite(tok) && tok > 0) sum += tok;
  }
  if (sum < 2) return null;
  const spanMs = Math.max(sampleSpanMs, now - first.ts);
  const rate = sum / (spanMs / 1000);
  return Number.isFinite(rate) && rate > 0.2 ? rate : null;
}
