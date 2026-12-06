// 把 Hub 事件增量折叠为对话条目：每个事件只替换受影响的那一条，已完成的回合保持引用不变。

import type { Event, EventEnvelope } from "../protocol";
import { tokens, VENDOR_NAME } from "./format";
import type { Entry, Part, Timeline, TurnEntry } from "./types";

export const EMPTY_TIMELINE: Timeline = {
  entries: [],
  open: null,
  firstSeq: null,
  lastSeq: 0,
  loaded: false,
  cleared: false,
  hasMore: false,
  loadingMore: false,
  lastUser: null,
  userPending: false,
  context: null,
};

export function foldEvents(events: EventEnvelope[], base: Timeline = EMPTY_TIMELINE): Timeline {
  return events.reduce(applyEvent, base);
}

/** 将更早一页历史事件折叠并无损拼接到当前时间线头部，保留进行中的回合索引与尾部状态。 */
export function prependOlderEvents(
  olderEvents: EventEnvelope[],
  hasMore: boolean,
  current: Timeline,
): Timeline {
  const older = closeOpen(foldEvents(olderEvents, EMPTY_TIMELINE));
  const existingKeys = new Set(current.entries.map((entry) => entry.key));
  const freshEntries = older.entries.filter((entry) => !existingKeys.has(entry.key));
  const nextFirstSeq =
    older.firstSeq !== null && current.firstSeq !== null
      ? Math.min(older.firstSeq, current.firstSeq)
      : (older.firstSeq ?? current.firstSeq);
  const cleared = current.cleared || older.cleared;
  return {
    ...current,
    entries: [...freshEntries, ...current.entries],
    open: current.open !== null ? current.open + freshEntries.length : null,
    firstSeq: nextFirstSeq,
    cleared,
    hasMore: cleared ? false : hasMore,
    loadingMore: false,
  };
}

export function applyEvent(tl: Timeline, env: EventEnvelope): Timeline {
  if (env.seq <= tl.lastSeq) return tl;
  const firstSeq = tl.firstSeq === null ? env.seq : Math.min(tl.firstSeq, env.seq);
  const t: Timeline = { ...tl, firstSeq, lastSeq: env.seq };
  const ev = env.event;
  switch (ev.type) {
    case "user_message": {
      const images = ev.images ?? [];
      const c = closeOpen(t);
      return push(
        { ...c, lastUser: { text: ev.text, images }, userPending: true },
        {
          kind: "user",
          key: `u${env.seq}`,
          ts: env.ts,
          text: ev.text,
          images,
        },
      );
    }
    case "turn_started": {
      const c = closeOpen(t);
      return { ...push(c, newTurn(c, env)), open: c.entries.length, userPending: false };
    }
    case "thinking_delta":
      return withOpen(t, env, (parts) => appendText(parts, "think", ev.text, env.seq));
    case "text_delta":
      return withOpen(t, env, (parts) => appendText(parts, "text", ev.text, env.seq));
    case "tool_started":
      return withOpen(t, env, (parts) => [
        ...parts,
        {
          kind: "tool",
          id: ev.call_id,
          name: ev.name,
          input: ev.input_summary,
          output: null,
          ok: null,
          startedAt: env.ts,
          durationMs: null,
        },
      ]);
    case "tool_finished":
      return withOpen(t, env, (parts) =>
        parts.map((p) =>
          p.kind === "tool" && p.id === ev.call_id
            ? {
                ...p,
                ok: ev.ok,
                output: ev.output_summary,
                durationMs: Math.max(0, env.ts - p.startedAt),
              }
            : p,
        ),
      );
    case "approval_requested":
      return withOpen(t, env, (parts) => [
        ...parts,
        {
          kind: "approval",
          id: ev.request.id,
          ts: env.ts,
          tool: ev.request.tool_name,
          command: ev.request.summary,
          reason: ev.request.detail,
          decision: null,
          by: "human",
          resolvedAt: null,
          cancelled: false,
        },
      ]);
    case "approval_resolved":
      return resolvePart(t, ev.approval_id, (p) =>
        p.kind === "approval"
          ? { ...p, decision: ev.decision, by: ev.resolved_by ?? "human", resolvedAt: env.ts }
          : p,
      );
    case "question_requested":
      return withOpen(t, env, (parts) => [
        ...parts,
        {
          kind: "question",
          id: ev.request.id,
          ts: env.ts,
          prompt: ev.request.prompt,
          options: ev.request.options,
          answer: null,
          by: "human",
          resolvedAt: null,
          cancelled: false,
        },
      ]);
    case "question_resolved":
      return resolvePart(t, ev.question_id, (p) =>
        p.kind === "question"
          ? { ...p, answer: ev.answer, by: ev.resolved_by ?? "human", resolvedAt: env.ts }
          : p,
      );
    case "context_updated":
      return { ...t, context: ev.used };
    case "turn_finished":
      return finishTurn(t, env, ev);
    case "session_cleared":
      return {
        ...EMPTY_TIMELINE,
        loaded: t.loaded,
        cleared: true,
        lastSeq: env.seq,
        context: 0,
      };
    case "agent_switched": {
      const c = closeOpen(t);
      const target = `${VENDOR_NAME[ev.to_provider]} · ${ev.to_model}`;
      const suffix = ev.handoff_path ? "（超长历史已生成 handoff.md）" : "（已延续上下文）";
      return push(c, {
        kind: "note",
        key: `sw${env.seq}`,
        ts: env.ts,
        text: `已切换至 ${target}${suffix}`,
      });
    }
    default:
      return t;
  }
}

/** 本地插入的条目（如 /help），不占用 Hub 序号。 */
export function appendLocal(tl: Timeline, entries: Entry[]): Timeline {
  return { ...tl, entries: [...tl.entries, ...entries] };
}

function push(t: Timeline, entry: Entry): Timeline {
  return { ...t, entries: [...t.entries, entry] };
}

function replaceAt(t: Timeline, index: number, entry: Entry): Timeline {
  const entries = t.entries.slice();
  entries[index] = entry;
  return { ...t, entries };
}

function openTurn(t: Timeline): TurnEntry | null {
  const e = t.open === null ? undefined : t.entries[t.open];
  return e?.kind === "turn" ? e : null;
}

function newTurn(t: Timeline, env: EventEnvelope): TurnEntry {
  return {
    kind: "turn",
    key: `t${env.seq}`,
    ts: env.ts,
    parts: [],
    state: "live",
    error: null,
    finishedAt: null,
    durationMs: 0,
    waitMs: 0,
    model: null,
    usage: null,
    retry: t.userPending ? t.lastUser : null,
    // 仅当当前时间线已有前置上下文且非用户提问触发时视为压缩回合，绝不把分页首页误吞为压缩注记。
    compactFrom: !t.userPending && t.entries.length > 0 && t.context !== null ? t.context : null,
  };
}

/** 对当前回合的片段做修改；回合尚未开始（如断线补齐从中途开始）时补建一个。 */
function withOpen(t: Timeline, env: EventEnvelope, update: (parts: Part[]) => Part[]): Timeline {
  let base = t;
  let turn = openTurn(base);
  if (!turn) {
    turn = { ...newTurn(base, env), compactFrom: null };
    base = { ...push(base, turn), open: base.entries.length, userPending: false };
  }
  return replaceAt(base, base.open ?? 0, { ...turn, parts: update(turn.parts) });
}

function appendText(parts: Part[], kind: "think" | "text", text: string, seq: number): Part[] {
  const last = parts[parts.length - 1];
  if (last && last.kind === kind)
    return [...parts.slice(0, -1), { ...last, text: last.text + text }];
  return [...parts, { kind, id: `${kind}${seq}`, text }];
}

function resolvePart(t: Timeline, id: string, patch: (p: Part) => Part): Timeline {
  for (let i = t.entries.length - 1; i >= 0; i -= 1) {
    const e = t.entries[i];
    if (e?.kind !== "turn") continue;
    const idx = e.parts.findIndex(
      (p) => (p.kind === "approval" || p.kind === "question") && p.id === id,
    );
    if (idx < 0) continue;
    const parts = e.parts.slice();
    const target = parts[idx];
    if (target) parts[idx] = patch(target);
    return replaceAt(t, i, { ...e, parts });
  }
  return t;
}

/** 回合结束时：仍未处理的审批与提问视为已取消，没等到结果的工具调用视为未完成。 */
function settlePending(parts: Part[]): Part[] {
  return parts.map((p) => {
    if (
      (p.kind === "approval" && p.decision === null) ||
      (p.kind === "question" && p.answer === null)
    )
      return { ...p, cancelled: true };
    if (p.kind === "tool" && p.ok === null) return { ...p, ok: false };
    return p;
  });
}

/** 新的用户消息或回合到来时，仍未结束的旧回合直接收尾。 */
function closeOpen(t: Timeline): Timeline {
  const turn = openTurn(t);
  if (!turn || t.open === null) return t;
  return {
    ...replaceAt(t, t.open, { ...turn, state: "done", parts: settlePending(turn.parts) }),
    open: null,
  };
}

function finishTurn(
  t: Timeline,
  env: EventEnvelope,
  ev: Extract<Event, { type: "turn_finished" }>,
): Timeline {
  const turn = openTurn(t);
  if (!turn || t.open === null) {
    return ev.error
      ? push(t, { kind: "error", key: `e${env.seq}`, ts: env.ts, error: ev.error })
      : t;
  }
  const state = ev.interrupted ? "stopped" : ev.ok ? "done" : "error";
  if (turn.compactFrom !== null && state === "done") {
    const text =
      t.context === null
        ? "上下文已压缩"
        : `上下文已压缩 · ${tokens(turn.compactFrom)} → ${tokens(t.context)}`;
    return {
      ...replaceAt(t, t.open, { kind: "note", key: turn.key, ts: env.ts, text }),
      open: null,
    };
  }
  const finished: TurnEntry = {
    ...turn,
    parts: settlePending(turn.parts),
    state,
    error: state === "error" ? (ev.error ?? { code: "turn_failed", detail: "" }) : null,
    finishedAt: env.ts,
    durationMs: ev.duration_ms ?? 0,
    waitMs: ev.wait_ms ?? 0,
    model: ev.model ?? null,
    usage: ev.usage ?? null,
  };
  return { ...replaceAt(t, t.open, finished), open: null };
}
