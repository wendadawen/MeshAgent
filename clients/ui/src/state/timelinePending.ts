// 时间线卡片槽位与待决审批/提问对账纯算法（供 timelineHelpers 复用，单向无环）。

import type { ApprovalRequest, QuestionRequest } from "../protocol";
import { EMPTY_TIMING, markPreBlocked } from "./timing";
import type { ApprovalPart, Part, Timeline, TurnEntry } from "./types";

export function cardKey(part: Part): string | null {
  return part.kind === "tool" || part.kind === "approval" || part.kind === "question"
    ? `${part.kind}:${part.id}`
    : null;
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
        if (
          live &&
          part.answer === null &&
          (part.answerPending || part.awaitingParent !== live.awaiting_parent)
        ) {
          turnChanged = true;
          return { ...part, answerPending: false, awaitingParent: live.awaiting_parent };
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
    if (!existingApprovals.has(req.id)) extraParts.push(approvalPart(req, req.created_at));
  }
  for (const req of questions) {
    if (!existingQuestions.has(req.id)) extraParts.push(questionPart(req, req.created_at));
  }
  if (extraParts.length === 0) return base;
  const openEntry = base.open !== null ? base.entries[base.open] : undefined;
  if (openEntry?.kind === "turn" && base.open !== null) {
    // 异步提问若早于当前活跃回合，独立挂为已完结合成条目，绝不误注入新回合污染 TTFT。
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
