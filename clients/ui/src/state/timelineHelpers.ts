// 时间线纯算法辅助：token 累加、上下文采样与跨页回合缝合。

import type { ApprovalRequest, QuestionRequest, TurnUsage } from "../protocol";
import {
  EMPTY_TIMING,
  calcTurnTiming,
  markPreBlocked,
  mergeRanges,
  mergeTurnTiming,
  type TimeRange,
} from "./timing";
import type {
  ApprovalPart,
  ContextPoint,
  Part,
  PendingRollback,
  Timeline,
  TurnEntry,
} from "./types";

/** 单会话内存中保留的最大上下文采样点数，避免极长会话无限增长。 */
const MAX_CONTEXT_POINTS = 200;

const BROWSER_COMPLETE_PREFIX = '::browser-complete{title="';

/** 浏览收尾标记属于界面控制信息。历史分片可能已把它与下一段答复拼在一起。 */
export function assistantReplyText(text: string, streaming: boolean): string {
  let visible = text;
  while (visible.startsWith(BROWSER_COMPLETE_PREFIX)) {
    const tail = visible.slice(BROWSER_COMPLETE_PREFIX.length);
    const end = /^[^"\r\n]+"\}(?:\r?\n)?/.exec(tail);
    if (!end) return streaming && /^[^"\r\n]*"?$/.test(tail) ? "" : visible;
    visible = tail.slice(end[0].length);
  }
  return streaming && BROWSER_COMPLETE_PREFIX.startsWith(visible) ? "" : visible;
}

function browserCompletePrefixLen(text: string): number {
  let pos = 0;
  while (text.startsWith(BROWSER_COMPLETE_PREFIX, pos)) {
    const tailStart = pos + BROWSER_COMPLETE_PREFIX.length;
    const nl = text.indexOf("\n", tailStart);
    const lineEnd = nl === -1 ? text.length : nl;
    const close = text.indexOf('"}', tailStart);
    if (close === -1 || close > lineEnd) return -1;
    pos = close + 2;
    if (text[pos] === "\r" && text[pos + 1] === "\n") pos += 2;
    else if (text[pos] === "\n") pos += 1;
  }
  return pos;
}

function hasNonWhitespaceFrom(text: string, start: number): boolean {
  for (let i = start; i < text.length; i += 1) {
    const c = text.charCodeAt(i);
    if (c !== 32 && c !== 9 && c !== 10 && c !== 13 && !/\s/.test(text[i] ?? "")) return true;
  }
  return false;
}

/** 提取本次流式增量的新增可见文本，过滤未闭合或已剥离的界面控制前缀（已越过前缀后走 O(delta) 快路径，避免 O(K²) 扫描）。 */
export function extractStreamDelta(
  parts: Part[],
  kind: "think" | "text",
  text: string,
): { visibleDelta: string; hasNonWhitespace: boolean } {
  if (kind !== "text") {
    return { visibleDelta: text, hasNonWhitespace: /\S/.test(text) };
  }
  const last = parts[parts.length - 1];
  const prevRaw = last?.kind === "text" ? last.text : "";
  if (prevRaw.length > 0) {
    const prefixEnd = browserCompletePrefixLen(prevRaw);
    if (prefixEnd >= 0) {
      const tailLen = prevRaw.length - prefixEnd;
      const mayBePartialPrefix =
        tailLen === 0 ||
        (tailLen < BROWSER_COMPLETE_PREFIX.length &&
          BROWSER_COMPLETE_PREFIX.startsWith(prevRaw.slice(prefixEnd)));
      if (!mayBePartialPrefix) {
        return {
          visibleDelta: text,
          hasNonWhitespace: /\S/.test(text) || hasNonWhitespaceFrom(prevRaw, prefixEnd),
        };
      }
    }
  }
  const prevVisible = assistantReplyText(prevRaw, true);
  const nextVisible = assistantReplyText(prevRaw + text, true);
  const visibleDelta = nextVisible.startsWith(prevVisible)
    ? nextVisible.slice(prevVisible.length)
    : nextVisible;
  return { visibleDelta, hasNonWhitespace: /\S/.test(nextVisible) };
}

export const EMPTY_USAGE: TurnUsage = {
  input_tokens: 0,
  output_tokens: 0,
  total_tokens: 0,
  cache_read_tokens: 0,
  cache_creation_tokens: 0,
};

export function addUsage(a: TurnUsage, b: TurnUsage): TurnUsage {
  return {
    input_tokens: a.input_tokens + b.input_tokens,
    output_tokens: a.output_tokens + b.output_tokens,
    total_tokens: a.total_tokens + b.total_tokens,
    cache_read_tokens: a.cache_read_tokens + b.cache_read_tokens,
    cache_creation_tokens: a.cache_creation_tokens + b.cache_creation_tokens,
  };
}

/** 与 Hub 使用相同的追加规则，优先保留首尾、边界及其前后水位。 */
export function pushContextPoint(history: ContextPoint[], point: ContextPoint): ContextPoint[] {
  const prev = history[history.length - 1];
  if (
    prev &&
    !prev.reset &&
    !point.reset &&
    prev.used === point.used &&
    prev.limit === point.limit
  ) {
    return history;
  }
  const next = [...history, point];
  if (next.length > MAX_CONTEXT_POINTS) {
    next.splice(0, next.length - MAX_CONTEXT_POINTS);
  }
  return next;
}

/** 合并未取得 Hub 统计快照时加载的前后两页水位。 */
export function mergeContextHistory(
  older: ContextPoint[],
  current: ContextPoint[],
): ContextPoint[] {
  if (older.length === 0) return current;
  if (current.length === 0) return older;
  const seen = new Set<number>();
  const combined: ContextPoint[] = [];
  for (const pt of [...older, ...current].sort((a, b) => a.seq - b.seq)) {
    if (seen.has(pt.seq)) continue;
    seen.add(pt.seq);
    combined.push(pt);
  }
  let out: ContextPoint[] = [];
  for (const pt of combined) {
    out = pushContextPoint(out, pt);
  }
  return out;
}

/** 按 Unicode 标量值从字符串尾部精准裁掉最多 `count` 个字符（正确处理 UTF-16 代理对 emoji）。 */
export function trimTrailingChars(text: string, count: number): { text: string; trimmed: number } {
  if (count <= 0 || text.length === 0) return { text, trimmed: 0 };
  let end = text.length;
  let trimmed = 0;
  while (end > 0 && trimmed < count) {
    const code = text.charCodeAt(end - 1);
    if (
      code >= 0xdc00 &&
      code <= 0xdfff &&
      end >= 2 &&
      text.charCodeAt(end - 2) >= 0xd800 &&
      text.charCodeAt(end - 2) <= 0xdbff
    ) {
      end -= 2;
    } else {
      end -= 1;
    }
    trimmed += 1;
  }
  return { text: end === text.length ? text : text.slice(0, end), trimmed };
}

/** 从回合末尾回滚指定通道的未落定草稿，遇工具或其它通道边界立即停止，不越界误删已提交内容。 */
export function rollbackParts(
  parts: Part[],
  kind: "text" | "think",
  chars: number,
): { parts: Part[]; remaining: number } {
  if (chars <= 0 || parts.length === 0) return { parts, remaining: Math.max(0, chars) };
  let remaining = chars;
  const next = parts.slice();
  while (remaining > 0 && next.length > 0) {
    const last = next[next.length - 1];
    if (!last || last.kind !== kind) break;
    const { text, trimmed } = trimTrailingChars(last.text, remaining);
    remaining -= trimmed;
    if (text.length === 0) next.pop();
    else next[next.length - 1] = { ...last, text };
  }
  return { parts: next, remaining };
}

/** 按 `call_id` 幂等插入或原地更新工具调用卡片，防止底层 CLI 刷新参数重复推送双卡片。 */
export function upsertToolStarted(
  parts: Part[],
  callId: string,
  name: string,
  inputSummary: string,
  ts: number,
): Part[] {
  for (let i = parts.length - 1; i >= 0; i -= 1) {
    const p = parts[i];
    if (p && p.kind === "tool" && p.id === callId) {
      const next = parts.slice();
      next[i] = {
        ...p,
        name: name || p.name,
        input: inputSummary.trim() ? inputSummary : p.input,
      };
      return next;
    }
  }
  return [
    ...parts,
    {
      kind: "tool",
      id: callId,
      name,
      input: inputSummary,
      output: null,
      ok: null,
      startedAt: ts,
      durationMs: null,
    },
  ];
}

/** 缝合跨页切分的同一回合：保留较早页前置片段，并用较新页终态覆盖同名工具/审批/提问。 */
export function mergeSplitTurn(older: TurnEntry, newer: TurnEntry): TurnEntry {
  // 若较新页首部存在跨页结转的流式回滚债务，先按「先正文后思考」顺序从较早页尾部扣减。
  let olderParts = older.parts;
  let carriedText = older.pendingRollback?.text ?? 0;
  let carriedThink = older.pendingRollback?.think ?? 0;
  if (newer.pendingRollback) {
    if (newer.pendingRollback.text > 0) {
      const res = rollbackParts(olderParts, "text", newer.pendingRollback.text);
      olderParts = res.parts;
      if (!older.hasStart && res.parts.length === 0) carriedText += res.remaining;
    }
    if (newer.pendingRollback.think > 0) {
      const res = rollbackParts(olderParts, "think", newer.pendingRollback.think);
      olderParts = res.parts;
      if (!older.hasStart && res.parts.length === 0) carriedThink += res.remaining;
    }
  }
  const nextRollback: PendingRollback | undefined =
    !older.hasStart && (carriedText > 0 || carriedThink > 0)
      ? { text: carriedText, think: carriedThink }
      : undefined;

  const newerById = new Map<string, Part>();
  for (const part of newer.parts) {
    if (part.kind === "tool" || part.kind === "approval" || part.kind === "question") {
      newerById.set(part.id, part);
    }
  }
  const merged: Part[] = [];
  const consumed = new Set<string>();
  const orphans = newer.orphanDecisions ?? {};
  const remainingOrphans = { ...orphans };
  for (const part of olderParts) {
    if (part.kind === "tool" || part.kind === "approval" || part.kind === "question") {
      const replacement = newerById.get(part.id);
      if (replacement) {
        if (part.kind === "tool" && replacement.kind === "tool" && !replacement.name) {
          merged.push({
            ...part,
            input: replacement.input.trim() ? replacement.input : part.input,
            ok: replacement.ok,
            output: replacement.output,
            durationMs: Math.max(0, replacement.startedAt - part.startedAt),
          });
        } else {
          merged.push(replacement);
        }
        consumed.add(part.id);
        delete remainingOrphans[part.id];
        continue;
      }
      const orphan = remainingOrphans[part.id];
      if (orphan) {
        delete remainingOrphans[part.id];
        if (part.kind === "approval" && orphan.kind === "approval") {
          merged.push({
            ...part,
            decision: orphan.decision,
            by: orphan.by,
            resolvedAt: orphan.resolvedAt,
            cancelled: false,
          });
          continue;
        }
        if (part.kind === "question" && orphan.kind === "question") {
          merged.push({
            ...part,
            answer: orphan.answer,
            by: orphan.by,
            awaitingParent: false,
            resolvedAt: orphan.resolvedAt,
            cancelled: false,
          });
          continue;
        }
        if (orphan.kind === "escalated" && part.kind === "question") {
          merged.push({ ...part, awaitingParent: false });
          continue;
        }
      }
    }
    merged.push(part);
  }
  for (const part of newer.parts) {
    if (
      (part.kind === "tool" || part.kind === "approval" || part.kind === "question") &&
      consumed.has(part.id)
    ) {
      continue;
    }
    const last = merged[merged.length - 1];
    if (last && (part.kind === "think" || part.kind === "text") && last.kind === part.kind) {
      merged[merged.length - 1] = { ...last, text: last.text + part.text };
    } else {
      merged.push(part);
    }
  }
  const mergedTiming = mergeTurnTiming(older, newer);
  return {
    ...newer,
    ts: older.ts,
    turnId: newer.turnId ?? older.turnId,
    hasStart: older.hasStart,
    parts: merged,
    ...mergedTiming,
    orphanDecisions: Object.keys(remainingOrphans).length > 0 ? remainingOrphans : undefined,
    pendingRollback: nextRollback,
  };
}

/** 将会话详情返回的实时待审批/待提问与已折叠时间线对齐（含同步最新 `awaitingParent` 状态）。 */
export function reconcilePending(
  tl: Timeline,
  approvals: ApprovalRequest[],
  questions: QuestionRequest[],
): Timeline {
  if (approvals.length === 0 && questions.length === 0) return tl;
  const approvalById = new Map(approvals.map((req) => [req.id, req]));
  const questionById = new Map(questions.map((req) => [req.id, req]));
  const existingApprovals = new Set<string>();
  const existingQuestions = new Set<string>();
  let synced = false;
  const nextEntries = tl.entries.map((entry) => {
    if (entry.kind !== "turn") return entry;
    let turnChanged = false;
    const parts = entry.parts.map((part) => {
      if (part.kind === "approval") {
        existingApprovals.add(part.id);
        const live = approvalById.get(part.id);
        if (live && part.decision === null) {
          turnChanged = true;
          return approvalPart(live, part.ts, part);
        }
      } else if (part.kind === "question") {
        existingQuestions.add(part.id);
        const live = questionById.get(part.id);
        if (live && part.answer === null && part.awaitingParent !== live.awaiting_parent) {
          turnChanged = true;
          return { ...part, awaitingParent: live.awaiting_parent };
        }
      }
      return part;
    });
    if (turnChanged) {
      synced = true;
      return { ...entry, parts };
    }
    return entry;
  });
  const base = synced ? { ...tl, entries: nextEntries } : tl;
  const extraParts: Part[] = [];
  for (const req of approvals) {
    if (existingApprovals.has(req.id)) continue;
    extraParts.push(approvalPart(req, req.created_at));
  }
  for (const req of questions) {
    if (existingQuestions.has(req.id)) continue;
    extraParts.push(questionPart(req, req.created_at));
  }
  if (extraParts.length === 0) return base;
  const openEntry = base.open !== null ? base.entries[base.open] : undefined;
  if (openEntry?.kind === "turn" && base.open !== null) {
    const entries = base.entries.slice();
    entries[base.open] = { ...openEntry, parts: [...openEntry.parts, ...extraParts] };
    return { ...base, entries };
  }
  const ts = approvals[0]?.created_at ?? questions[0]?.created_at ?? Date.now();
  const synthetic: TurnEntry = {
    kind: "turn",
    key: `pending-${ts}`,
    ts,
    parts: extraParts,
    state: "live",
    error: null,
    finishedAt: null,
    durationMs: 0,
    waitMs: 0,
    provider: null,
    model: null,
    usage: null,
    retry: null,
    compactFrom: null,
    genMs: 0,
    genEstTokens: 0,
    lastStreamAt: null,
    streamSamples: [],
    timing: markPreBlocked(EMPTY_TIMING),
  };
  return { ...base, entries: [...base.entries, synthetic], open: base.entries.length };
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
  if (turn.durationMs < 300) return 0;
  const toolRanges: TimeRange[] = [];
  const waitRanges: TimeRange[] = [];
  for (const p of turn.parts) {
    if (p.kind === "tool" && p.durationMs !== null && p.durationMs > 0) {
      toolRanges.push([p.startedAt, p.startedAt + p.durationMs]);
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
  const inferences = turn.usage?.inferences;
  if (inferences && inferences.length > 0) {
    let validOut = 0;
    let validMs = 0;
    let allTimed = true;
    for (const inf of inferences) {
      if (
        typeof inf.stream_ms === "number" &&
        Number.isFinite(inf.stream_ms) &&
        inf.stream_ms > 0 &&
        inf.output_tokens > 0
      ) {
        validOut += inf.output_tokens;
        validMs += inf.stream_ms;
      } else if (inf.output_tokens > 0) {
        allTimed = false;
      }
    }
    if (allTimed && validOut >= 2 && validMs >= 300) {
      const rate = validOut / (validMs / 1000);
      return rate > 0.2 ? { rate, estimated: false } : null;
    }
  }
  if (turn.usage && turn.usage.output_tokens > 0) {
    const llmMs = calcTurnLlmMs(turn);
    if (llmMs < 300) return null;
    const { ttft } = calcTurnTiming(turn);
    const decodeMs =
      ttft.value !== null && !ttft.estimated && ttft.value > 0 && llmMs - ttft.value >= 300
        ? llmMs - ttft.value
        : llmMs;
    const rate = turn.usage.output_tokens / (decodeMs / 1000);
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

function approvalPart(req: ApprovalRequest, ts: number, previous?: ApprovalPart): ApprovalPart {
  return {
    kind: "approval",
    id: req.id,
    ts,
    decision: null,
    by: "human",
    resolvedAt: null,
    cancelled: false,
    ...previous,
    tool: req.tool_name,
    command: req.summary,
    reason: req.detail,
  };
}

/** 按 `id` 幂等插入或原地更新待审批卡片，杜绝加载窗口与实时推送竞态产生双卡片。 */
export function upsertApprovalPart(parts: Part[], req: ApprovalRequest, ts: number): Part[] {
  const index = parts.findIndex((p) => p.kind === "approval" && p.id === req.id);
  const previous = parts[index];
  if (previous?.kind !== "approval") return [...parts, approvalPart(req, ts)];
  const next = parts.slice();
  next[index] = approvalPart(req, ts, previous);
  return next;
}

function questionPart(req: QuestionRequest, ts: number): Extract<Part, { kind: "question" }> {
  return {
    kind: "question",
    id: req.id,
    ts,
    items: req.items,
    deferred: Boolean(req.deferred),
    answer: null,
    by: "human",
    awaitingParent: req.awaiting_parent,
    resolvedAt: null,
    cancelled: false,
  };
}

/** 按 `id` 幂等插入或原地更新待提问卡片。 */
export function upsertQuestionPart(parts: Part[], req: QuestionRequest, ts: number): Part[] {
  const exists = parts.some((p) => p.kind === "question" && p.id === req.id);
  if (exists) {
    return parts.map((p) =>
      p.kind === "question" && p.id === req.id
        ? {
            ...p,
            items: req.items,
            deferred: Boolean(req.deferred),
            awaitingParent: req.awaiting_parent,
          }
        : p,
    );
  }
  return [...parts, questionPart(req, ts)];
}
