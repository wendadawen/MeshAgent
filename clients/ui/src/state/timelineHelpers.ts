// 时间线纯算法辅助：token 累加、上下文采样点压缩识别与跨页腰斩回合缝合。

import type { ApprovalRequest, QuestionRequest, TurnUsage } from "../protocol";
import type { ContextPoint, Part, Timeline, TurnEntry } from "./types";

/** 单会话内存中保留的最大上下文采样点数，避免极长会话无限增长。 */
const MAX_CONTEXT_POINTS = 200;
/** 触发压缩回落标记的下降比例阈值（低于前值的 85% 视为压缩回落）。 */
const COMPACT_DROP_RATIO = 0.85;

export const EMPTY_USAGE: TurnUsage = {
  input_tokens: 0,
  output_tokens: 0,
  total_tokens: 0,
  cache_read_tokens: 0,
  cache_creation_tokens: 0,
};

export function addUsage(a: TurnUsage, b: TurnUsage): TurnUsage {
  const cost =
    a.cost_usd_micros !== undefined || b.cost_usd_micros !== undefined
      ? (a.cost_usd_micros ?? 0) + (b.cost_usd_micros ?? 0)
      : undefined;
  return {
    input_tokens: a.input_tokens + b.input_tokens,
    output_tokens: a.output_tokens + b.output_tokens,
    total_tokens: a.total_tokens + b.total_tokens,
    cache_read_tokens: a.cache_read_tokens + b.cache_read_tokens,
    cache_creation_tokens: a.cache_creation_tokens + b.cache_creation_tokens,
    ...(cost !== undefined ? { cost_usd_micros: cost } : {}),
  };
}

/** 追加上下文采样点：自动去重连续平稳点，并识别显著回落为压缩节点。 */
export function pushContextPoint(history: ContextPoint[], raw: ContextPoint): ContextPoint[] {
  const prev = history[history.length - 1];
  if (prev && !raw.reset && prev.used === raw.used && prev.limit === raw.limit) {
    return history;
  }
  const reset =
    raw.reset ??
    (prev && !prev.reset && prev.used > 0 && raw.used < prev.used * COMPACT_DROP_RATIO
      ? "compact"
      : undefined);
  const point: ContextPoint = reset ? { ...raw, reset } : raw;
  const next = [...history, point];
  return next.length > MAX_CONTEXT_POINTS ? next.slice(next.length - MAX_CONTEXT_POINTS) : next;
}

/** 合并前后两页上下文曲线采样点，按 seq 去重升序并补齐接缝处的压缩标记。 */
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

/** 缝合跨页切分的同一回合：保留较早页前置片段，并用较新页终态覆盖同名工具/审批/提问。 */
export function mergeSplitTurn(older: TurnEntry, newer: TurnEntry): TurnEntry {
  const newerById = new Map<string, Part>();
  for (const part of newer.parts) {
    if (part.kind === "tool" || part.kind === "approval" || part.kind === "question") {
      newerById.set(part.id, part);
    }
  }
  const merged: Part[] = [];
  const consumed = new Set<string>();
  for (const part of older.parts) {
    if (part.kind === "tool" || part.kind === "approval" || part.kind === "question") {
      const replacement = newerById.get(part.id);
      if (replacement) {
        if (part.kind === "tool" && replacement.kind === "tool" && !replacement.name) {
          merged.push({
            ...part,
            ok: replacement.ok,
            output: replacement.output,
            durationMs: Math.max(0, replacement.startedAt - part.startedAt),
          });
        } else {
          merged.push(replacement);
        }
        consumed.add(part.id);
        continue;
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
  return {
    ...newer,
    ts: older.ts,
    parts: merged,
    genMs: older.genMs + newer.genMs,
    genEstTokens: older.genEstTokens + newer.genEstTokens,
  };
}

/** 将会话详情返回的实时待审批/待提问与已折叠时间线对齐，避免超长回合中被翻页窗口截断而漏显。 */
export function reconcilePending(
  tl: Timeline,
  approvals: ApprovalRequest[],
  questions: QuestionRequest[],
): Timeline {
  if (approvals.length === 0 && questions.length === 0) return tl;
  const existingApprovals = new Set<string>();
  const existingQuestions = new Set<string>();
  for (const entry of tl.entries) {
    if (entry.kind !== "turn") continue;
    for (const part of entry.parts) {
      if (part.kind === "approval") existingApprovals.add(part.id);
      else if (part.kind === "question") existingQuestions.add(part.id);
    }
  }
  const extraParts: Part[] = [];
  for (const req of approvals) {
    if (existingApprovals.has(req.id)) continue;
    extraParts.push({
      kind: "approval",
      id: req.id,
      ts: req.created_at,
      tool: req.tool_name,
      command: req.summary,
      reason: req.detail,
      decision: null,
      by: "human",
      resolvedAt: null,
      cancelled: false,
    });
  }
  for (const req of questions) {
    if (existingQuestions.has(req.id)) continue;
    extraParts.push({
      kind: "question",
      id: req.id,
      ts: req.created_at,
      prompt: req.prompt,
      options: req.options,
      answer: null,
      by: "human",
      resolvedAt: null,
      cancelled: false,
    });
  }
  if (extraParts.length === 0) return tl;
  const openEntry = tl.open !== null ? tl.entries[tl.open] : undefined;
  if (openEntry?.kind === "turn" && tl.open !== null) {
    const entries = tl.entries.slice();
    entries[tl.open] = { ...openEntry, parts: [...openEntry.parts, ...extraParts] };
    return { ...tl, entries };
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
  };
  return { ...tl, entries: [...tl.entries, synthetic], open: tl.entries.length };
}
