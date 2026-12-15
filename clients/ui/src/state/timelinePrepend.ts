// 时间线跨页缝合与回合收尾纯函数：从 timeline.ts 拆出以控制单文件体量并保持无环单向依赖。

import type { EventEnvelope } from "../protocol";
import { tokens } from "./format";
import { addUsage, applyDecision, mergeContextHistory, mergeSplitTurn } from "./timelineHelpers";
import type { Entry, Part, Timeline, TurnEntry } from "./types";

export function openTurn(t: Timeline): TurnEntry | null {
  const e = t.open === null ? undefined : t.entries[t.open];
  return e?.kind === "turn" ? e : null;
}

/** 回合结束时：仍未处理的审批与同步提问视为已取消；正常结束时保留异步提问卡片待用户点击。 */
export function settlePending(parts: Part[], keepDeferred = false): Part[] {
  return parts.map((p) => {
    if (p.kind === "approval" && p.decision === null) return { ...p, cancelled: true };
    if (p.kind === "question" && p.answer === null && !(keepDeferred && p.deferred))
      return { ...p, cancelled: true };
    if (p.kind === "tool" && p.ok === null) return { ...p, ok: false };
    return p;
  });
}

/** 新的用户消息或回合到来时，仍未结束的旧回合直接收尾。 */
export function closeOpen(t: Timeline): Timeline {
  const turn = openTurn(t);
  if (!turn || t.open === null) return t;
  const entries = t.entries;
  entries[t.open] = { ...turn, state: "done", parts: settlePending(turn.parts) };
  return { ...t, entries, open: null };
}

export function compactText(before: number, after: number | undefined) {
  return after === undefined || !before || after >= before
    ? "上下文已压缩"
    : `上下文已压缩 · ${tokens(before)} → ${tokens(after)}`;
}

/** 正常结束和跨页缝合后都按同一规则收尾。 */
export function finalizeEntry(turn: TurnEntry): Entry {
  if (turn.state === "live") return turn;
  if (turn.compactFrom !== null && turn.state === "done" && !turn.parts.length) {
    const after = turn.measuredContext;
    return {
      kind: "note",
      key: turn.key,
      ts: turn.finishedAt ?? turn.ts,
      text: compactText(turn.compactFrom, after),
      ...(turn.compactFrom === 0 && after !== undefined ? { compactTo: after } : {}),
    };
  }
  return {
    ...turn,
    parts: settlePending(turn.parts, turn.state === "done"),
    lastStreamAt: null,
    streamSamples: [],
  };
}

/** 先按游标去掉重叠区间，再折叠并缝合跨页回合；权威统计不受翻页影响。 */
export function prependOlderPage(
  olderEvents: EventEnvelope[],
  hasMore: boolean,
  current: Timeline,
  emptyTimeline: Timeline,
  fold: (events: EventEnvelope[], base?: Timeline) => Timeline,
): Timeline {
  const before = current.firstSeq ?? Infinity;
  const old = fold(olderEvents.filter((e) => e.seq < before));
  const flags = { hasMore, loadingMore: false, loadEarlierFailed: false };
  if (old === emptyTimeline) return { ...current, ...flags };
  if (old.entries === emptyTimeline.entries) old.entries = [];
  const older = openTurn(old);
  const first = current.entries[0];
  let skip = 0;
  let context = current.contextSeq ? current.context : old.context;
  let contextSeq = current.contextSeq ?? old.contextSeq;
  let open = current.open === null ? null : current.open + old.entries.length;
  if (
    older &&
    old.open !== null &&
    first?.kind === "turn" &&
    !first.hasStart &&
    (!older.turnId || !first.turnId || older.turnId === first.turnId)
  ) {
    const turn = mergeSplitTurn(older, first);
    old.entries[old.open] = finalizeEntry(turn);
    if (
      turn.compactFrom !== null &&
      turn.state !== "live" &&
      (turn.state === "done" || turn.compactBoundary) &&
      (!current.contextSeq || current.contextSeq <= (first.endSeq ?? 0))
    ) {
      context = turn.measuredContext ?? null;
      contextSeq = first.endSeq;
    }
    skip = 1;
    if (open !== null) open--;
  } else if (first) {
    closeOpen(old);
    // 水位更新和 turn_finished 也可能各在一页，保留夹在两页之间的实测值。
    if (
      !old.entries.length &&
      first.kind === "turn" &&
      !first.hasStart &&
      (old.headContext !== undefined || old.headCompactBoundary)
    ) {
      old.entries.push({
        ...first,
        measuredContext: first.measuredContext ?? old.headContext,
        compactBoundary: old.headCompactBoundary || first.compactBoundary,
      });
      skip = 1;
    } else if (first.kind === "note" && first.compactTo !== undefined && old.context !== null) {
      old.entries.push({
        ...first,
        text: compactText(old.context, first.compactTo),
        compactTo: undefined,
      });
      skip = 1;
    } else if (first.kind === "turn" && first.hasStart && old.userPending && !first.retry) {
      old.entries.push({ ...first, retry: old.lastUser });
      skip = 1;
    }
  } else if (older && old.open !== null) {
    open = old.open;
    old.entries[old.open] = {
      ...older,
      measuredContext: current.headContext ?? older.measuredContext,
      compactBoundary: current.headCompactBoundary || older.compactBoundary,
    };
  }
  const unresolved = { ...old.orphanDecisions, ...current.orphanDecisions };
  for (const [key, value] of Object.entries(unresolved)) {
    if (applyDecision(old.entries, key, value)) delete unresolved[key];
  }
  const entries = old.entries.concat(current.entries.slice(skip));
  const stats = current.statsAuthoritative
    ? {}
    : {
        contextHistory: mergeContextHistory(old.contextHistory, current.contextHistory),
        contextPeak: Math.max(current.contextPeak, old.contextPeak),
        contextCompactions: current.contextCompactions + old.contextCompactions,
        turnCount: current.turnCount + old.turnCount,
        totalUsage: addUsage(current.totalUsage, old.totalUsage),
        hasUsage: current.hasUsage || old.hasUsage,
        statsSeq: Math.max(current.statsSeq, old.statsSeq),
      };
  return {
    ...current,
    ...flags,
    ...stats,
    entries,
    open,
    firstSeq: old.firstSeq,
    lastSeq: Math.max(old.lastSeq, current.lastSeq),
    context,
    contextSeq,
    lastUser: current.lastUser ?? old.lastUser,
    userPending: first ? current.userPending : old.userPending,
    headContext: !old.entries.length ? (current.headContext ?? old.headContext) : old.headContext,
    headCompactBoundary:
      old.headCompactBoundary || (!old.entries.length && current.headCompactBoundary),
    orphanDecisions: hasMore && Object.keys(unresolved).length ? unresolved : undefined,
  };
}
