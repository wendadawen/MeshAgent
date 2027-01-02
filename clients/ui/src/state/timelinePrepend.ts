// 时间线跨页缝合与回合收尾纯函数：从 timeline.ts 拆出以控制单文件体量并保持无环单向依赖。

import type { EventEnvelope } from "../protocol";
import { tokens } from "../lib/format";
import {
  addUsage,
  applyDecision,
  cardKey,
  isSyntheticPendingTurn,
  mergeContextHistory,
  mergeSplitTurn,
} from "./timelineHelpers";
import type { Entry, Part, Timeline, TurnEntry } from "./types";

export function openTurn(t: Timeline): TurnEntry | null {
  const e = t.open === null ? undefined : t.entries[t.open];
  return e?.kind === "turn" ? e : null;
}

/** 回合结束时：仍未处理的审批与同步提问视为已取消；正常结束时保留异步提问卡片待用户点击。 */
function settlePending(parts: Part[], keepDeferred = false): Part[] {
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

function compactText(before: number, after: number | undefined) {
  return after === undefined || !before || after >= before
    ? "上下文已压缩"
    : `上下文已压缩 · ${tokens(before)} → ${tokens(after)}`;
}

/** 记录已折叠成 compact note 的原回合 turnId，避免重复 turn_finished 二次累加统计。 */
const compactNoteTurnIds = new WeakMap<Entry, string>();

export function getCompactNoteTurnId(entry: Entry): string | undefined {
  return compactNoteTurnIds.get(entry);
}

/** 正常结束和跨页缝合后都按同一规则收尾。 */
export function finalizeEntry(turn: TurnEntry): Entry {
  if (turn.state === "live") return turn;
  const hasMeaningfulParts = turn.parts.some(
    (p) => (p.kind !== "text" && p.kind !== "think") || p.text.trim().length > 0,
  );
  if (turn.compactFrom !== null && turn.state === "done" && !hasMeaningfulParts) {
    const after = turn.measuredContext;
    const note: Entry = {
      kind: "note",
      key: turn.key,
      ts: turn.finishedAt ?? turn.ts,
      text: compactText(turn.compactFrom, after),
      ...(turn.compactFrom === 0 && after !== undefined ? { compactTo: after } : {}),
    };
    if (turn.turnId) compactNoteTurnIds.set(note, turn.turnId);
    return note;
  }
  return {
    ...turn,
    parts: settlePending(turn.parts, turn.state === "done"),
    lastStreamAt: null,
    streamSamples: [],
  };
}

/** 旧页出现真实同 cardKey 卡片后，将合成 pending-* 回合中的最新决策回填至真实卡片并剔除重复 Part。 */
function dedupeSyntheticPending(
  entries: Entry[],
  open: number | null,
  fallbackOpen: number | null,
  liveFallback?: TurnEntry | null,
): { entries: Entry[]; open: number | null } {
  const realCards = new Set<string>();
  let hasSynthetic = false;
  for (const entry of entries) {
    if (entry.kind !== "turn") continue;
    if (isSyntheticPendingTurn(entry)) {
      hasSynthetic = true;
      continue;
    }
    for (const part of entry.parts) {
      const key = cardKey(part);
      if (key) realCards.add(key);
    }
  }
  if (!hasSynthetic || realCards.size === 0) return { entries, open };

  for (const entry of entries) {
    if (entry.kind !== "turn" || !isSyntheticPendingTurn(entry)) continue;
    for (const part of entry.parts) {
      const key = cardKey(part);
      if (!key || !realCards.has(key)) continue;
      if (part.kind === "approval" && part.decision !== null && part.resolvedAt !== null) {
        applyDecision(entries, key, {
          kind: "approval",
          decision: part.decision,
          by: part.by,
          resolvedAt: part.resolvedAt,
        });
      } else if (part.kind === "question" && part.answer !== null && part.resolvedAt !== null) {
        applyDecision(entries, key, {
          kind: "question",
          answer: part.answer,
          by: part.by,
          resolvedAt: part.resolvedAt,
        });
      } else if (
        part.kind === "question" &&
        part.answer === null &&
        part.awaitingParent === false
      ) {
        applyDecision(entries, key, { kind: "escalated" });
      }
    }
  }

  const cleaned: Entry[] = [];
  let nextOpen: number | null = null;
  let fellBack = false;
  for (let i = 0; i < entries.length; i += 1) {
    const entry = entries[i]!;
    if (entry.kind !== "turn" || !isSyntheticPendingTurn(entry)) {
      if (open === i) nextOpen = cleaned.length;
      cleaned.push(entry);
      continue;
    }
    const remaining = entry.parts.filter((p) => {
      const key = cardKey(p);
      return !key || !realCards.has(key);
    });
    if (remaining.length === 0) {
      if (open === i) {
        nextOpen = fallbackOpen;
        fellBack = true;
      }
      continue;
    }
    if (remaining.length !== entry.parts.length) {
      const allDeferred = remaining.every((p) => p.kind === "question" && p.deferred);
      if (allDeferred && open === i) {
        cleaned.push({ ...entry, state: "done", parts: remaining });
        nextOpen = fallbackOpen;
        fellBack = true;
      } else {
        if (open === i) nextOpen = cleaned.length;
        cleaned.push({ ...entry, parts: remaining });
      }
    } else {
      if (open === i) nextOpen = cleaned.length;
      cleaned.push(entry);
    }
  }
  if (fellBack && nextOpen !== null && liveFallback && cleaned[nextOpen]?.kind === "turn") {
    cleaned[nextOpen] = { ...(cleaned[nextOpen] as TurnEntry), state: "live" };
  }
  return { entries: cleaned, open: nextOpen };
}

/** 折叠更早的一页并接到当前时间线前面。 */
export function prependOlderPage(
  olderEvents: EventEnvelope[],
  hasMore: boolean,
  current: Timeline,
  emptyTimeline: Timeline,
  fold: (events: EventEnvelope[], base?: Timeline) => Timeline,
): Timeline {
  const before = current.firstSeq ?? Infinity;
  const old = fold(
    olderEvents.filter(
      (e) => typeof e.seq === "number" && Number.isFinite(e.seq) && e.seq < before,
    ),
  );
  // 空页或全重叠页时 firstSeq 无法推进，强制收口 hasMore 防止分页请求死循环。
  if (old === emptyTimeline) {
    return { ...current, hasMore: false, loadingMore: false, loadEarlierFailed: false };
  }
  return joinOlder(
    old.entries === emptyTimeline.entries ? { ...old, entries: [] } : old,
    hasMore,
    current,
  );
}

const entrySeq = (entry: Entry) => Number(/^(?:u|t|sw|e)(\d+)$/.exec(entry.key)?.[1] ?? NaN);

/** 历史片段是否从一个完整条目开始，可以直接接在更早的内容后面。 */
export const startsClean = (tl: Timeline) =>
  !(tl.entries[0]?.kind === "turn" && !tl.entries[0].hasStart);

/** 重拉得到最新一段后，把此前翻出的更早内容按序号接回去；两段不相连时只保留新的。 */
export function keepEarlier(old: Timeline | undefined, fresh: Timeline): Timeline {
  const cut = fresh.firstSeq;
  if (
    !old ||
    old.fromCache ||
    cut === null ||
    old.firstSeq === null ||
    old.firstSeq >= cut ||
    old.lastSeq < cut ||
    !startsClean(fresh)
  ) {
    return fresh;
  }
  const entries = old.entries.filter((entry) => entrySeq(entry) < cut);
  const last = entries.at(-1);
  const pendingUser = last?.kind === "user" ? { text: last.text, images: last.images } : null;
  return joinOlder(
    {
      ...old,
      entries,
      open: null,
      lastSeq: cut - 1,
      userPending: pendingUser !== null,
      lastUser: pendingUser ?? old.lastUser,
    },
    old.hasMore,
    fresh,
  );
}

/** 接上更早的一段并缝合跨段回合；`old` 的条目数组归本函数所有，权威统计不受影响。 */
function joinOlder(old: Timeline, hasMore: boolean, current: Timeline): Timeline {
  const flags = { hasMore, loadingMore: false, loadEarlierFailed: false };
  const older = openTurn(old);
  const firstRealIdx = current.entries.findIndex((e) => !isSyntheticPendingTurn(e));
  const first = firstRealIdx >= 0 ? current.entries[firstRealIdx] : undefined;
  let currentTail = current.entries;
  let context = current.contextSeq ? current.context : old.context;
  let contextSeq = current.contextSeq ?? old.contextSeq;
  let open = current.open === null ? null : current.open + old.entries.length;
  let fallbackOpen: number | null = null;
  let liveFallback: TurnEntry | null = null;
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
    currentTail = current.entries
      .slice(0, firstRealIdx)
      .concat(current.entries.slice(firstRealIdx + 1));
    if (current.open === null) open = turn.state === "live" ? old.open : null;
    else if (current.open === firstRealIdx) open = turn.state === "live" ? old.open : null;
    else if (current.open < firstRealIdx) {
      open = old.entries.length + current.open;
      if (turn.state === "live") {
        fallbackOpen = old.open;
        liveFallback = turn;
        old.entries[old.open] = { ...turn, state: "done" };
      }
    } else open = old.entries.length + current.open - 1;
  } else if (first) {
    closeOpen(old);
    // 水位更新和 turn_finished 也可能各在一页，保留夹在两页之间的实测值。
    if (
      firstRealIdx === 0 &&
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
      currentTail = current.entries.slice(1);
    } else if (
      firstRealIdx === 0 &&
      first.kind === "note" &&
      first.compactTo !== undefined &&
      old.context !== null
    ) {
      const stitched: Entry = {
        ...first,
        text: compactText(old.context, first.compactTo),
        compactTo: undefined,
      };
      const origTurnId = compactNoteTurnIds.get(first);
      if (origTurnId) compactNoteTurnIds.set(stitched, origTurnId);
      old.entries.push(stitched);
      currentTail = current.entries.slice(1);
    } else if (
      firstRealIdx === 0 &&
      first.kind === "turn" &&
      first.hasStart &&
      old.userPending &&
      !first.retry
    ) {
      old.entries.push({ ...first, retry: old.lastUser });
      currentTail = current.entries.slice(1);
    }
  } else if (older && old.open !== null) {
    fallbackOpen = old.open;
    const mergedOlder: TurnEntry = {
      ...older,
      measuredContext: current.headContext ?? older.measuredContext,
      compactBoundary: current.headCompactBoundary || older.compactBoundary,
    };
    if (open === null) {
      open = old.open;
      old.entries[old.open] = mergedOlder;
    } else {
      // 仅剩合成 pending-* 且其自身为 live 时，先收口旧回合避免出现双 live；若合成项被完全去重再恢复。
      liveFallback = mergedOlder;
      old.entries[old.open] = { ...mergedOlder, state: "done" };
    }
  }
  const unresolved = { ...old.orphanDecisions, ...current.orphanDecisions };
  for (const [key, value] of Object.entries(unresolved)) {
    if (applyDecision(old.entries, key, value)) delete unresolved[key];
  }
  const rawEntries = old.entries.concat(currentTail);
  const deduped = dedupeSyntheticPending(rawEntries, open, fallbackOpen, liveFallback);
  const { entries } = deduped;
  open = deduped.open;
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
