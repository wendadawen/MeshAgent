// 把 Hub 事件增量折叠为对话条目：每个事件只替换受影响的那一条，已完成的回合保持引用不变。

import type { Event, EventEnvelope } from "../protocol";
import { estimateTokens, tokens, VENDOR_NAME } from "./format";
import type { ContextPoint, Entry, Part, Timeline, TurnEntry } from "./types";

/** 两个吐字增量块间隔超过该阈值时视为经历工具/审批空窗，不计入活跃生成耗时。 */
const STREAM_GAP_MAX_MS = 2000;
/** 流式实时速度滑动窗口长度（毫秒）。 */
const SPEED_WINDOW_MS = 2500;
/** 单会话内存中保留的最大上下文采样点数，避免极长会话无限增长。 */
const MAX_CONTEXT_POINTS = 200;
/** 触发压缩回落标记的下降比例阈值（低于前值的 85% 视为压缩回落）。 */
const COMPACT_DROP_RATIO = 0.85;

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
  contextHistory: [],
};

export function foldEvents(events: EventEnvelope[], base: Timeline = EMPTY_TIMELINE): Timeline {
  return events.reduce(applyEvent, base);
}

/** 将更早一页历史事件折叠并无损拼接到当前时间线头部，无缝缝合跨页腰斩回合与上下文曲线。 */
export function prependOlderEvents(
  olderEvents: EventEnvelope[],
  hasMore: boolean,
  current: Timeline,
): Timeline {
  const foldedOlder = foldEvents(olderEvents, EMPTY_TIMELINE);
  const olderOpen = openTurn(foldedOlder);
  const currentFirst = current.entries[0];
  let olderEntries: Entry[];
  let currentEntries = current.entries;
  let openOffset: number;

  if (olderOpen && foldedOlder.open !== null && currentFirst?.kind === "turn") {
    // 较早页末尾未收口回合与当前页头部孤立回合属于同一回合的跨页切分，合并而非误判失败。
    const mergedTurn = mergeSplitTurn(olderOpen, currentFirst);
    olderEntries = foldedOlder.entries.slice(0, foldedOlder.open);
    const existingKeys = new Set(currentEntries.slice(1).map((entry) => entry.key));
    olderEntries = olderEntries.filter((entry) => !existingKeys.has(entry.key));
    currentEntries = [mergedTurn, ...currentEntries.slice(1)];
    openOffset = olderEntries.length;
  } else {
    const older = closeOpen(foldedOlder);
    const existingKeys = new Set(currentEntries.map((entry) => entry.key));
    olderEntries = older.entries.filter((entry) => !existingKeys.has(entry.key));
    openOffset = olderEntries.length;
  }

  const nextFirstSeq =
    foldedOlder.firstSeq !== null && current.firstSeq !== null
      ? Math.min(foldedOlder.firstSeq, current.firstSeq)
      : (foldedOlder.firstSeq ?? current.firstSeq);
  const cleared = current.cleared || foldedOlder.cleared;
  const contextHistory = mergeContextHistory(foldedOlder.contextHistory, current.contextHistory);
  return {
    ...current,
    entries: [...olderEntries, ...currentEntries],
    open: current.open !== null ? current.open + openOffset : null,
    firstSeq: nextFirstSeq,
    cleared,
    hasMore: cleared ? false : hasMore,
    loadingMore: false,
    contextHistory,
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
      return withOpenStream(t, env, "think", ev.text);
    case "text_delta":
      return withOpenStream(t, env, "text", ev.text);
    case "tool_started":
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        lastStreamAt: null,
        parts: [
          ...turn.parts,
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
        ],
      }));
    case "tool_finished":
      return withOpen(t, env, (parts) => {
        let matched = false;
        const next = parts.map((p) => {
          if (p.kind !== "tool" || p.id !== ev.call_id) return p;
          matched = true;
          return {
            ...p,
            ok: ev.ok,
            output: ev.output_summary,
            durationMs: Math.max(0, env.ts - p.startedAt),
          };
        });
        if (matched) return next;
        // 跨页切分在 tool_started 与 tool_finished 之间时暂存终态，等待向上翻页缝合。
        return [
          ...next,
          {
            kind: "tool",
            id: ev.call_id,
            name: "",
            input: "",
            output: ev.output_summary,
            ok: ev.ok,
            startedAt: env.ts,
            durationMs: null,
          },
        ];
      });
    case "approval_requested":
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        lastStreamAt: null,
        parts: [
          ...turn.parts,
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
        ],
      }));
    case "approval_resolved":
      return resolvePart(t, ev.approval_id, (p) =>
        p.kind === "approval"
          ? { ...p, decision: ev.decision, by: ev.resolved_by ?? "human", resolvedAt: env.ts }
          : p,
      );
    case "question_requested":
      return withOpenTurn(t, env, (turn) => ({
        ...turn,
        lastStreamAt: null,
        parts: [
          ...turn.parts,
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
        ],
      }));
    case "question_resolved":
      return resolvePart(t, ev.question_id, (p) =>
        p.kind === "question"
          ? { ...p, answer: ev.answer, by: ev.resolved_by ?? "human", resolvedAt: env.ts }
          : p,
      );
    case "context_updated":
      return {
        ...t,
        context: ev.used,
        contextHistory: pushContextPoint(t.contextHistory, {
          seq: env.seq,
          ts: env.ts,
          used: ev.used,
          limit: ev.limit,
        }),
      };
    case "turn_finished":
      return finishTurn(t, env, ev);
    case "session_cleared":
      return {
        ...EMPTY_TIMELINE,
        loaded: t.loaded,
        cleared: true,
        lastSeq: env.seq,
        context: 0,
        contextHistory: [{ seq: env.seq, ts: env.ts, used: 0, limit: 0, reset: "clear" }],
      };
    case "agent_switched": {
      const c = closeOpen(t);
      const hasContext =
        Boolean(ev.handoff_path) || c.entries.some((e) => e.kind === "user" || e.kind === "turn");
      const target = `${VENDOR_NAME[ev.to_provider]} · ${ev.to_model}`;
      const suffix = ev.handoff_path
        ? "（超长历史已生成 handoff.md）"
        : hasContext
          ? "（已延续上下文）"
          : "";
      const prevPoint = c.contextHistory[c.contextHistory.length - 1];
      const nextHistory =
        prevPoint && prevPoint.used > 0
          ? pushContextPoint(c.contextHistory, {
              seq: env.seq,
              ts: env.ts,
              used: 0,
              limit: 0,
              reset: "switch",
            })
          : c.contextHistory;
      return {
        ...push(c, {
          kind: "note",
          key: `sw${env.seq}`,
          ts: env.ts,
          text: `已切换至 ${target}${suffix}`,
          switched: {
            provider: ev.to_provider,
            model: ev.to_model,
            handoffPath: ev.handoff_path ?? null,
            hasContext,
          },
        }),
        context: null,
        contextHistory: nextHistory,
      };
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
    provider: null,
    model: null,
    usage: null,
    retry: t.userPending ? t.lastUser : null,
    // 仅当当前时间线已有前置上下文且非用户提问触发时视为压缩回合，绝不把分页首页误吞为压缩注记。
    compactFrom: !t.userPending && t.entries.length > 0 && t.context !== null ? t.context : null,
    genMs: 0,
    genEstTokens: 0,
    lastStreamAt: null,
    streamSamples: [],
  };
}

/** 对当前回合做整体更新；回合尚未开始（如断线补齐从中途开始）时补建一个。 */
function withOpenTurn(
  t: Timeline,
  env: EventEnvelope,
  update: (turn: TurnEntry) => TurnEntry,
): Timeline {
  let base = t;
  let turn = openTurn(base);
  if (!turn) {
    turn = { ...newTurn(base, env), compactFrom: null };
    base = { ...push(base, turn), open: base.entries.length, userPending: false };
  }
  return replaceAt(base, base.open ?? 0, update(turn));
}

/** 对当前回合的片段做修改。 */
function withOpen(t: Timeline, env: EventEnvelope, update: (parts: Part[]) => Part[]): Timeline {
  return withOpenTurn(t, env, (turn) => ({ ...turn, parts: update(turn.parts) }));
}

/** 追加思考或正文增量，并同步累计活跃吐字耗时与 2.5s 滑动窗口估算 token 样本。 */
function withOpenStream(
  t: Timeline,
  env: EventEnvelope,
  kind: "think" | "text",
  text: string,
): Timeline {
  return withOpenTurn(t, env, (turn) => {
    const est = estimateTokens(text);
    const deltaMs = turn.lastStreamAt !== null ? Math.max(0, env.ts - turn.lastStreamAt) : 0;
    const addMs = deltaMs > 0 && deltaMs <= STREAM_GAP_MAX_MS ? deltaMs : 0;
    const cutoff = env.ts - SPEED_WINDOW_MS;
    const samples = turn.streamSamples.filter((s) => s.ts >= cutoff);
    if (est > 0) samples.push({ ts: env.ts, tokens: est });
    return {
      ...turn,
      parts: appendText(turn.parts, kind, text, env.seq),
      genMs: turn.genMs + addMs,
      genEstTokens: turn.genEstTokens + est,
      lastStreamAt: env.ts,
      streamSamples: samples,
    };
  });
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
    provider: ev.provider ?? null,
    model: ev.model ?? null,
    usage: ev.usage ?? null,
    lastStreamAt: null,
    streamSamples: [],
  };
  return { ...replaceAt(t, t.open, finished), open: null };
}

/** 追加上下文采样点：自动去重连续平稳点，并识别显著回落为压缩节点。 */
function pushContextPoint(history: ContextPoint[], raw: ContextPoint): ContextPoint[] {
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
function mergeContextHistory(older: ContextPoint[], current: ContextPoint[]): ContextPoint[] {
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
function mergeSplitTurn(older: TurnEntry, newer: TurnEntry): TurnEntry {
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
