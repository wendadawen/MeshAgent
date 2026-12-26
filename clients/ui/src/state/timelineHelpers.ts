// 时间线纯算法辅助：token 累加、上下文采样与跨页回合缝合。

import type { ApprovalRequest, QuestionRequest, TurnUsage } from "../protocol";
import { EMPTY_TIMING, markPreBlocked, mergeTurnTiming } from "./timing";
import type {
  ApprovalPart,
  ContextPoint,
  Part,
  OrphanDecision,
  Entry,
  Timeline,
  TurnEntry,
} from "./types";

/** 单会话内存中保留的最大上下文采样点数，避免极长会话无限增长。 */
const MAX_CONTEXT_POINTS = 200;

const BROWSER_COMPLETE_PREFIX = '::browser-complete{title="';

/** 浏览收尾标记的结束位置。`open` 为最后一截尚未闭合。快慢路径只扫这一处。 */
function browserPrefixEnd(text: string): { end: number; open: boolean } {
  let end = 0;
  const mark = BROWSER_COMPLETE_PREFIX;
  while (text.startsWith(mark, end)) {
    const from = end + mark.length;
    let quote = from;
    while (quote < text.length && !/["\r\n]/.test(text[quote]!)) quote++;
    if (quote === from || text[quote] !== '"' || text[quote + 1] !== "}")
      return { end, open: true };
    end = quote + 2;
    if (text.startsWith("\r\n", end)) end += 2;
    else if (text[end] === "\n") end += 1;
  }
  return { end, open: false };
}

function isPrefixFragment(tail: string): boolean {
  return BROWSER_COMPLETE_PREFIX.startsWith(tail);
}

/** 剥掉浏览收尾标记。流式阶段未闭合或只剩前缀碎片时先隐藏。 */
export function assistantReplyText(text: string, streaming: boolean): string {
  const { end, open } = browserPrefixEnd(text);
  if (open) {
    const tail = text.slice(end + BROWSER_COMPLETE_PREFIX.length);
    return streaming && /^[^"\r\n]*"?$/.test(tail) ? "" : text;
  }
  const rest = text.slice(end);
  return streaming && isPrefixFragment(rest) ? "" : rest;
}

/** 只缓存已越过控制前缀的块；回滚和翻页合并会换块，自动重新解析。 */
const visibleBodies = new WeakSet<Part>();

/** 连续增量复用本批私有的 parts；普通正文一旦可见，后续只扫描本次增量。 */
export function appendStream(
  parts: Part[],
  kind: "text" | "think",
  text: string,
  seq: number,
  ts: number,
  owned?: Part[],
) {
  const last = parts.at(-1);
  const previous = last?.kind === kind ? last : undefined;
  // 空增量不新建空 Part，避免阻断跨通道 stream_rollback 并破坏 compact 折叠。
  if (!text && !previous) {
    return { parts, visibleDelta: "", hasNonWhitespace: false };
  }
  const raw = previous?.text ?? "";
  const combined = raw + text;
  const part: Part =
    kind === "think"
      ? {
          kind,
          id: previous?.id ?? `${kind}${seq}`,
          text: combined,
          ts: previous?.kind === "think" ? previous.ts : ts,
        }
      : { kind, id: previous?.id ?? `${kind}${seq}`, text: combined };
  const next = parts === owned ? parts : parts.slice();
  if (previous) next[next.length - 1] = part;
  else next.push(part);
  let visibleDelta = text;
  if (kind === "text" && combined) {
    if ((previous && visibleBodies.has(previous)) || !combined.startsWith(":"))
      visibleBodies.add(part);
    else {
      const old = assistantReplyText(raw, true);
      const visible = assistantReplyText(combined, true);
      visibleDelta = visible.startsWith(old) ? visible.slice(old.length) : visible;
      if (visible) visibleBodies.add(part);
    }
  }
  return { parts: next, visibleDelta, hasNonWhitespace: /\S/.test(visibleDelta) };
}

export const EMPTY_USAGE: TurnUsage = {
  input_tokens: 0,
  output_tokens: 0,
  total_tokens: 0,
  cache_read_tokens: 0,
  cache_creation_tokens: 0,
};

const safeCount = (v: unknown): number => (typeof v === "number" && Number.isFinite(v) ? v : 0);

export function addUsage(a: TurnUsage, b: TurnUsage): TurnUsage {
  return {
    input_tokens: safeCount(a.input_tokens) + safeCount(b.input_tokens),
    output_tokens: safeCount(a.output_tokens) + safeCount(b.output_tokens),
    total_tokens: safeCount(a.total_tokens) + safeCount(b.total_tokens),
    cache_read_tokens: safeCount(a.cache_read_tokens) + safeCount(b.cache_read_tokens),
    cache_creation_tokens: safeCount(a.cache_creation_tokens) + safeCount(b.cache_creation_tokens),
  };
}

/** 与 Hub 一致，连续相同水位去重，滚动保留最近 200 点。 */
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
  // 调用方已按 firstSeq 去掉重叠区间，只需处理接缝处的重复值。
  const head = current[0]!;
  const joined = pushContextPoint(
    older.at(-1)!.seq < head.seq ? older : older.filter((p) => p.seq < head.seq),
    head,
  );
  return joined.concat(current.slice(1)).slice(-MAX_CONTEXT_POINTS);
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
function rollbackParts(
  parts: Part[],
  kind: "text" | "think",
  chars: number,
): { parts: Part[]; remaining: number } {
  if (chars <= 0 || parts.length === 0) return { parts, remaining: Math.max(0, chars) };
  let remaining = chars;
  const next = parts.slice();
  while (remaining > 0 && next.length > 0) {
    const last = next[next.length - 1];
    if (!last) break;
    if ((last.kind === "text" || last.kind === "think") && last.text.length === 0) {
      next.pop();
      continue;
    }
    if (last.kind !== kind) break;
    const { text, trimmed } = trimTrailingChars(last.text, remaining);
    remaining -= trimmed;
    if (text.length === 0) next.pop();
    else next[next.length - 1] = { ...last, text };
  }
  return { parts: next, remaining };
}

function findCardSlot(
  parts: Part[],
  kind: "tool" | "approval" | "question",
  id: string,
  slotMap?: Map<string, number>,
): number {
  const key = `${kind}:${id}`;
  const hinted = slotMap?.get(key);
  if (hinted !== undefined && parts[hinted]?.kind === kind && parts[hinted].id === id) {
    return hinted;
  }
  for (let i = parts.length - 1; i >= 0; i -= 1) {
    const p = parts[i];
    if (p && p.kind === kind && p.id === id) {
      slotMap?.set(key, i);
      return i;
    }
  }
  return -1;
}

/** 按 `call_id` 幂等插入或原地更新工具调用卡片，防止底层 CLI 刷新参数重复推送双卡片。 */
export function upsertToolStarted(
  parts: Part[],
  callId: string,
  name: string,
  inputSummary: string,
  ts: number,
  owned?: Part[],
  slotMap?: Map<string, number>,
): Part[] {
  const idx = findCardSlot(parts, "tool", callId, slotMap);
  const next = parts === owned ? parts : parts.slice();
  if (idx >= 0) {
    const p = next[idx] as Extract<Part, { kind: "tool" }>;
    next[idx] = { ...p, name: name || p.name, input: inputSummary.trim() ? inputSummary : p.input };
    return next;
  }
  slotMap?.set(`tool:${callId}`, next.length);
  next.push({
    kind: "tool",
    id: callId,
    name,
    input: inputSummary,
    output: null,
    ok: null,
    startedAt: ts,
    durationMs: null,
  });
  return next;
}

/** 回滚仅在尚未找到起点且没有遇到边界时结转；下一页按原事件顺序重放。 */
export function rollbackTurn(turn: TurnEntry, kind: "think" | "text", chars: number): TurnEntry {
  const { parts, remaining } = rollbackParts(turn.parts, kind, chars);
  const carry = !turn.hasStart && remaining > 0 && !parts.length;
  const debt = turn.pendingRollback ?? { text: 0, think: 0 };
  return {
    ...turn,
    parts,
    lastStreamAt: null,
    streamSamples: [],
    ...(carry
      ? {
          pendingRollback: { ...debt, [kind]: debt[kind] + remaining },
          rollbackSteps: [...(turn.rollbackSteps ?? []), { kind, chars: remaining }],
        }
      : {}),
    ...(!parts.length
      ? {
          genMs: 0,
          genEstTokens: 0,
          timing: { ...EMPTY_TIMING, preBlocked: turn.timing?.preBlocked ?? false },
        }
      : {}),
  };
}

export function cardKey(part: Part): string | null {
  return part.kind === "tool" || part.kind === "approval" || part.kind === "question"
    ? `${part.kind}:${part.id}`
    : null;
}

export function isSyntheticPendingTurn(entry: Entry): boolean {
  return entry.kind === "turn" && entry.key.startsWith("pending-");
}

/** 同一回合的切片复用实时回滚规则；起点数据来自旧页，收尾数据来自新页。 */
export function mergeSplitTurn(older: TurnEntry, newer: TurnEntry): TurnEntry {
  for (const step of newer.rollbackSteps ?? []) older = rollbackTurn(older, step.kind, step.chars);
  const merged = older.parts.slice();
  const slots = new Map<string, number>();
  merged.forEach((part, i) => {
    const key = cardKey(part);
    if (key) slots.set(key, i);
  });
  for (const part of newer.parts) {
    const key = cardKey(part);
    const i = key ? slots.get(key) : undefined;
    const last = merged.at(-1);
    if (i !== undefined) {
      const prev = merged[i];
      if (prev?.kind === "tool" && part.kind === "tool") {
        // 已完成的工具卡片不得被重放的 tool_started（ok=null）覆写回未完成态。
        if (prev.ok !== null && part.ok === null) {
          merged[i] = {
            ...prev,
            name: prev.name || part.name,
            input: prev.input.trim() ? prev.input : part.input,
            startedAt: part.startedAt < prev.startedAt ? part.startedAt : prev.startedAt,
          };
        } else {
          const end = part.durationMs === null ? part.startedAt : part.startedAt + part.durationMs;
          merged[i] = {
            ...part,
            name: part.name || prev.name,
            input: part.input.trim() ? part.input : prev.input,
            startedAt: prev.startedAt,
            durationMs: part.ok === null ? null : Math.max(0, end - prev.startedAt),
          };
        }
      } else if (prev?.kind === "approval" && part.kind === "approval") {
        // 已决审批不得被重放的 approval_requested（decision=null）覆写回未决态。
        merged[i] =
          prev.decision !== null && part.decision === null
            ? {
                ...part,
                decision: prev.decision,
                by: prev.by,
                resolvedAt: prev.resolvedAt,
                cancelled: prev.cancelled,
              }
            : part;
      } else if (prev?.kind === "question" && part.kind === "question") {
        // 已答提问或已升级提问不得被重放的 question_requested 覆写回未决态。
        merged[i] =
          prev.answer !== null && part.answer === null
            ? {
                ...part,
                answer: prev.answer,
                by: prev.by,
                resolvedAt: prev.resolvedAt,
                awaitingParent: prev.awaitingParent,
                cancelled: prev.cancelled,
              }
            : prev.awaitingParent === false && part.awaitingParent
              ? { ...part, awaitingParent: false }
              : part;
      } else merged[i] = part;
    } else if ((part.kind === "think" || part.kind === "text") && last?.kind === part.kind) {
      merged[merged.length - 1] = { ...last, text: last.text + part.text };
    } else merged.push(part);
  }
  return {
    ...newer,
    ...mergeTurnTiming(older, newer),
    ts: older.ts,
    hasStart: older.hasStart,
    turnId: newer.turnId ?? older.turnId,
    retry: older.retry ?? newer.retry,
    compactFrom: older.compactFrom,
    measuredContext: newer.measuredContext ?? older.measuredContext,
    compactBoundary: older.compactBoundary || newer.compactBoundary,
    parts: merged,
    pendingRollback: older.pendingRollback,
    rollbackSteps: older.rollbackSteps,
  };
}

/** 遍历更新全部匹配 cardKey 的条目后再返回是否命中（兼容合成 pending 回合与真实回合同时存在）。 */
export function applyDecision(entries: Entry[], key: string, value: OrphanDecision): boolean {
  let matched = false;
  for (let i = entries.length - 1; i >= 0; i--) {
    const entry = entries[i];
    if (entry?.kind !== "turn") continue;
    let parts: Part[] | null = null;
    for (let j = 0; j < entry.parts.length; j += 1) {
      const part = entry.parts[j];
      if (!part || cardKey(part) !== key) continue;
      let updated: Part | null = null;
      if (part.kind === "approval" && value.kind === "approval") {
        updated = { ...part, ...value, cancelled: false };
      } else if (part.kind === "question" && value.kind === "question") {
        updated = { ...part, ...value, awaitingParent: false, cancelled: false };
      } else if (part.kind === "question" && value.kind === "escalated") {
        updated = { ...part, awaitingParent: false };
      }
      if (!updated) continue;
      parts ??= entry.parts.slice();
      parts[j] = updated;
      matched = true;
    }
    if (parts) entries[i] = { ...entry, parts };
  }
  return matched;
}

export function emptyTurn(key: string, ts: number): TurnEntry {
  return {
    kind: "turn",
    key,
    ts,
    parts: [],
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
    timing: EMPTY_TIMING,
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
    // 异步提问若早于当前活跃回合（来自更早页/旧回合），独立挂为已完结合成条目，绝不误注入新回合污染 TTFT。
    const deferredOld: Part[] = [];
    const currentParts: Part[] = [];
    for (const part of extraParts) {
      if (part.kind === "question" && part.deferred && part.ts < openEntry.ts) {
        deferredOld.push(part);
      } else {
        currentParts.push(part);
      }
    }
    const entries = base.entries.slice();
    let nextOpen = base.open;
    if (currentParts.length > 0) {
      entries[nextOpen] = { ...openEntry, parts: [...openEntry.parts, ...currentParts] };
    }
    if (deferredOld.length > 0) {
      const defTs = deferredOld[0]!.kind === "question" ? deferredOld[0]!.ts : Date.now();
      const synthetic: TurnEntry = {
        ...emptyTurn(`pending-${defTs}`, defTs),
        state: "done",
        parts: deferredOld,
        timing: markPreBlocked(EMPTY_TIMING),
      };
      entries.splice(nextOpen, 0, synthetic);
      nextOpen += 1;
    }
    return { ...base, entries, open: nextOpen };
  }
  const ts = approvals[0]?.created_at ?? questions[0]?.created_at ?? Date.now();
  const allDeferredQuestions = extraParts.every((p) => p.kind === "question" && p.deferred);
  const synthetic: TurnEntry = {
    ...emptyTurn(`pending-${ts}`, ts),
    state: allDeferredQuestions ? "done" : "live",
    parts: extraParts,
    timing: markPreBlocked(EMPTY_TIMING),
  };
  return {
    ...base,
    entries: [...base.entries, synthetic],
    open: allDeferredQuestions ? null : base.entries.length,
  };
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
export function upsertApprovalPart(
  parts: Part[],
  req: ApprovalRequest,
  ts: number,
  owned?: Part[],
  slotMap?: Map<string, number>,
): Part[] {
  const index = findCardSlot(parts, "approval", req.id, slotMap);
  const next = parts === owned ? parts : parts.slice();
  const previous = index >= 0 ? next[index] : undefined;
  if (previous?.kind !== "approval") {
    slotMap?.set(`approval:${req.id}`, next.length);
    next.push(approvalPart(req, ts));
    return next;
  }
  next[index] = approvalPart(req, ts, previous);
  return next;
}

function questionPart(req: QuestionRequest, ts: number): Extract<Part, { kind: "question" }> {
  return {
    kind: "question",
    id: req.id,
    ts,
    items: req.items ?? [],
    deferred: Boolean(req.deferred),
    answer: null,
    by: "human",
    awaitingParent: req.awaiting_parent,
    resolvedAt: null,
    cancelled: false,
  };
}

/** 按 `id` 幂等插入或原地更新待提问卡片。 */
export function upsertQuestionPart(
  parts: Part[],
  req: QuestionRequest,
  ts: number,
  owned?: Part[],
  slotMap?: Map<string, number>,
): Part[] {
  const index = findCardSlot(parts, "question", req.id, slotMap);
  const next = parts === owned ? parts : parts.slice();
  const previous = index >= 0 ? next[index] : undefined;
  if (previous?.kind !== "question") {
    slotMap?.set(`question:${req.id}`, next.length);
    next.push(questionPart(req, ts));
    return next;
  }
  next[index] = {
    ...previous,
    items: req.items ?? [],
    deferred: Boolean(req.deferred),
    awaitingParent: req.awaiting_parent,
  };
  return next;
}
