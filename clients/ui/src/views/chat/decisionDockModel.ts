// 停靠待决区纯模型与 WeakMap 增量索引：避免流式文本每帧全量扫描整条时间线。

import { useMesh } from "../../state/store";
import type {
  ApprovalPart,
  PendingItem,
  QuestionPart,
  Timeline,
  TurnEntry,
} from "../../state/types";

type DecisionPart = ApprovalPart | QuestionPart;

export interface DockedDecisionItem {
  key: string;
  sessionId: string;
  requestId: string;
  isChild: boolean;
  sourceTitle: string | null;
  part: DecisionPart;
  ts: number;
}

const EMPTY_DECISION_PARTS: readonly DecisionPart[] = [];
const EMPTY_STRING_LIST: readonly string[] = [];
export const EMPTY_STRING_SET: ReadonlySet<string> = new Set();

function isPendingPart(part: DecisionPart): boolean {
  if (part.cancelled) return false;
  return part.kind === "approval"
    ? part.decision === null
    : !part.answerPending && part.answer === null;
}

let partTokenSeq = 0;
const partTokens = new WeakMap<DecisionPart, number>();
function partToken(part: DecisionPart): number {
  let id = partTokens.get(part);
  if (id === undefined) {
    id = partTokenSeq += 1;
    partTokens.set(part, id);
  }
  return id;
}

const turnDecisionCache = new WeakMap<
  TurnEntry,
  { pending: readonly DecisionPart[]; resolved: readonly string[] }
>();
const timelineDecisionCache = new WeakMap<
  Timeline,
  { pendingDigest: string; pendingParts: readonly DecisionPart[]; resolvedIds: readonly string[] }
>();

/** 按 TurnEntry 与 Timeline 引用增量缓存待决与已决摘要，流式文本增量时避免重复全量扫描整条时间线。 */
export function inspectTimelineDecisions(timeline: Timeline | undefined) {
  if (!timeline) {
    return {
      pendingDigest: "",
      pendingParts: EMPTY_DECISION_PARTS,
      resolvedIds: EMPTY_STRING_LIST,
    };
  }
  const hit = timelineDecisionCache.get(timeline);
  if (hit) return hit;
  let pendingParts: DecisionPart[] | null = null;
  let resolvedIds: string[] | null = null;
  for (const entry of timeline.entries) {
    if (entry.kind !== "turn") continue;
    let turnInfo = turnDecisionCache.get(entry);
    if (!turnInfo) {
      let pending: DecisionPart[] | null = null;
      let resolved: string[] | null = null;
      for (const part of entry.parts) {
        if (part.kind !== "approval" && part.kind !== "question") continue;
        if (isPendingPart(part)) (pending ??= []).push(part);
        else (resolved ??= []).push(part.id);
      }
      turnInfo = {
        pending: pending ?? EMPTY_DECISION_PARTS,
        resolved: resolved ?? EMPTY_STRING_LIST,
      };
      turnDecisionCache.set(entry, turnInfo);
    }
    if (turnInfo.pending.length > 0) (pendingParts ??= []).push(...turnInfo.pending);
    if (turnInfo.resolved.length > 0) (resolvedIds ??= []).push(...turnInfo.resolved);
  }
  const finalPending = pendingParts ?? EMPTY_DECISION_PARTS;
  const pendingDigest =
    finalPending.length > 0 ? finalPending.map((p) => String(partToken(p))).join(",") : "";
  const result = {
    pendingDigest,
    pendingParts: finalPending,
    resolvedIds: resolvedIds ?? EMPTY_STRING_LIST,
  };
  timelineDecisionCache.set(timeline, result);
  return result;
}

function lookupCachedPart(sessionId: string, requestId: string): DecisionPart | null {
  const tl = useMesh.getState().timelines[sessionId];
  if (!tl) return null;
  for (let i = tl.entries.length - 1; i >= 0; i -= 1) {
    const entry = tl.entries[i];
    if (!entry || entry.kind !== "turn") continue;
    for (let j = entry.parts.length - 1; j >= 0; j -= 1) {
      const part = entry.parts[j];
      if (part && (part.kind === "approval" || part.kind === "question") && part.id === requestId) {
        return part;
      }
    }
  }
  return null;
}

export interface ChildDigestEntry {
  id: string;
  waiting: boolean;
  title: string;
}

/** 安全编码子会话摘要（JSON 序列化，根治标题含 \\n / \\0 伪造子会话 ID 注入）。 */
export function encodeChildDigest(rows: readonly ChildDigestEntry[]): string {
  return rows.length > 0 ? JSON.stringify(rows.map((r) => [r.id, r.waiting ? 1 : 0, r.title])) : "";
}

export function parseChildDigest(digest: string): {
  childTitleMap: Map<string, string>;
  waitingChildIds: string;
  waitingChildIdSet: Set<string>;
} {
  const titleMap = new Map<string, string>();
  const waiting: string[] = [];
  if (digest) {
    try {
      const parsed: unknown = JSON.parse(digest);
      if (Array.isArray(parsed)) {
        for (const row of parsed) {
          if (!Array.isArray(row) || row.length < 3) continue;
          const id = typeof row[0] === "string" ? row[0] : "";
          const waitFlag = row[1] === 1;
          const title = typeof row[2] === "string" ? row[2] : "";
          if (!id) continue;
          titleMap.set(id, title || "子会话");
          if (waitFlag) waiting.push(id);
        }
      }
    } catch {
      // 忽略异常格式，绝不崩溃或注入伪造条目。
    }
  }
  return {
    childTitleMap: titleMap,
    waitingChildIds: waiting.join(","),
    waitingChildIdSet: new Set(waiting),
  };
}

export function pendingItemToDocked(item: PendingItem, sourceTitle: string): DockedDecisionItem {
  const cached = lookupCachedPart(item.sessionId, item.id);
  if (item.kind === "approval") {
    return {
      key: `${item.sessionId}:${item.id}`,
      sessionId: item.sessionId,
      requestId: item.id,
      isChild: true,
      sourceTitle,
      ts: item.ts,
      part: {
        kind: "approval",
        id: item.id,
        ts: item.ts,
        tool: cached?.kind === "approval" ? cached.tool : item.tool || "操作",
        command: item.command,
        reason: item.reason,
        decision: null,
        by: "human",
        resolvedAt: null,
        cancelled: false,
      },
    };
  }
  const items =
    cached?.kind === "question" && cached.items.length > 0
      ? cached.items
      : item.items.length > 0
        ? item.items
        : [
            {
              id: item.id,
              prompt: item.prompt,
              options: item.options,
              multi_select: false,
              required: false,
              allow_text: true,
            },
          ];
  return {
    key: `${item.sessionId}:${item.id}`,
    sessionId: item.sessionId,
    requestId: item.id,
    isChild: true,
    sourceTitle,
    ts: item.ts,
    part: {
      kind: "question",
      id: item.id,
      ts: item.ts,
      items,
      deferred: cached?.kind === "question" ? cached.deferred : item.deferred,
      answer: null,
      by: "human",
      awaitingParent: false,
      resolvedAt: null,
      cancelled: false,
    },
  };
}
