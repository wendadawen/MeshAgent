// 显式协作模拟场景（?scenario=collaboration）：最小 4 项 8 轮夹具与协作控制契约。

import type {
  CollabChild,
  CollabTurn,
  Command,
  Event,
  EventEnvelope,
  Reply,
  Session,
} from "../protocol";
import { makeSession } from "./mockData";
import { mockError } from "./mockHub";

export type MockScenario = "default" | "collaboration";
export const COLLAB_PARENT_ID = "s-collab";

export interface MockCollabDeps {
  sessions: Session[];
  history: EventEnvelope[];
  push: (sid: string | null, event: Event) => number;
  patch: (id: string, partial: Partial<Session>) => void;
  stop: (id: string) => boolean;
}

export function resolveMockScenario(explicit?: MockScenario): MockScenario {
  if (explicit) return explicit;
  const q = typeof globalThis.location === "object" ? globalThis.location.search : "";
  return new URLSearchParams(q).get("scenario") === "collaboration" ? "collaboration" : "default";
}

const isBusy = (s: Session) => s.status === "running" || s.status === "waiting_approval";
const strip = (t: CollabTurn): CollabTurn => ({ ...t, summary: null, error: null });
const fin = (id: string, s: Session, ok: boolean, interrupted = false, detail?: string): Event => ({
  type: "turn_finished",
  turn_id: id,
  ok,
  interrupted,
  duration_ms: 3_000,
  wait_ms: 0,
  provider: s.provider,
  model: s.model,
  usage: null,
  error: detail ? { code: "turn_failed", detail } : null,
});

const SEEDS = [
  ["协议核对", "claude", "sonnet", "idle", "done", true, "快照与分页边界已核对。"],
  ["手机视口", "cursor", "grok-4.7", "idle", "done", false, "窄屏展开与停止不遮挡输入区。"],
  ["桌面焦点", "agy", "gemini-4-neon", "error", "error", false, "切回主会话后焦点未恢复。"],
  ["归档压测", "codex", "gpt-5.6-mini", "running", "running", false, "正在复核断连与独立继续..."],
] as const;

export function createMockCollab(deps: MockCollabDeps, scenario: MockScenario) {
  const turns: CollabTurn[] = [];
  const snaps = new Map<string, Pick<Session, "title" | "provider" | "model" | "archived">>();
  const find = (id: string) => deps.sessions.find((s) => s.id === id);
  const need = (id: string) => {
    const s = find(id);
    if (!s) throw mockError("not_found");
    return s;
  };
  const lastSeq = (sid: string) =>
    deps.history.reduce((m, e) => (e.session_id === sid ? Math.max(m, e.seq) : m), 0);
  const emit = (t: CollabTurn) =>
    deps.push(t.parent_id, { type: "collab_turn_updated", turn: strip(t) });

  function addTurn(
    s: Session,
    tid: string,
    round: number,
    st: CollabTurn["status"],
    handled: number | null,
    text: string,
    ts: number,
  ) {
    const start_seq = deps.push(s.id, { type: "turn_started", turn_id: tid, kind: "chat" });
    const mid = deps.push(s.id, { type: "text_delta", text });
    const end =
      st === "running"
        ? null
        : deps.push(
            s.id,
            fin(tid, s, st === "done", false, st === "error" ? "焦点回归校验失败" : undefined),
          );
    turns.push({
      turn_id: tid,
      parent_id: COLLAB_PARENT_ID,
      child_id: s.id,
      round,
      status: st,
      start_seq,
      end_seq: end ?? (st === "running" ? null : mid),
      summary: null,
      error: null,
      handled_at: handled,
      created_at: ts,
      finished_at: end ? ts + 4_000 : null,
    });
  }

  if (scenario === "collaboration") {
    const ago = (m: number) => Date.now() - m * 60_000;
    const p = makeSession({
      id: COLLAB_PARENT_ID,
      title: "多端协作发布联调",
      provider: "codex",
      model: "gpt-5.6-sol",
      unread: true,
      context_used: 48_600,
      updated_at: ago(1),
    });
    deps.sessions.unshift(p);
    deps.push(p.id, { type: "user_message", text: "并行检查四块联调项，完成后汇总。", images: [] });
    deps.push(p.id, { type: "turn_started", turn_id: "cp-1", kind: "chat" });
    deps.push(p.id, { type: "text_delta", text: "已分派 4 项协作任务，正在汇总结果。" });
    deps.push(p.id, fin("cp-1", p, true));
    SEEDS.forEach(([title, provider, model, status, r2, handled, text], i) => {
      const ts = ago(12 - i);
      const c = makeSession({
        id: `s-collab-${i + 1}`,
        parent_id: p.id,
        title,
        provider,
        model,
        status,
        unread: false,
        updated_at: ago(2 + i),
      });
      deps.sessions.push(c);
      addTurn(c, `ct-${i + 1}-1`, 1, "done", ts + 5_000, `${title}基线正常。`, ts);
      addTurn(c, `ct-${i + 1}-2`, 2, r2, handled ? ts + 15_000 : null, text, ts + 10_000);
    });
  }

  function closeTurns(pid: string, cid?: string, cutoff?: number) {
    const now = Date.now();
    for (const t of turns) {
      if (t.parent_id !== pid || (cid && t.child_id !== cid)) continue;
      if (t.status === "running" || t.end_seq === null) {
        Object.assign(t, {
          status: "interrupted",
          end_seq: cutoff ?? lastSeq(t.child_id),
          finished_at: now,
          handled_at: t.handled_at ?? now,
        });
        emit(t);
      } else if (t.handled_at === null) {
        t.handled_at = now;
        emit(t);
      }
    }
  }

  function stopOne(s: Session, pid: string | null): boolean {
    const hadRun = deps.stop(s.id);
    if (!hadRun && !isBusy(s)) return false;
    if (!hadRun) {
      const open =
        pid && turns.find((t) => t.parent_id === pid && t.child_id === s.id && t.end_seq === null);
      if (open) closeTurns(pid, s.id, deps.push(s.id, fin(open.turn_id, s, false, true)));
      deps.patch(s.id, { status: "idle", unread: false });
    }
    return true;
  }

  function listChildren(pid: string): CollabChild[] {
    const ids = new Set([
      ...deps.sessions.filter((s) => s.parent_id === pid).map((s) => s.id),
      ...turns.filter((t) => t.parent_id === pid).map((t) => t.child_id),
    ]);
    return [...ids].flatMap((cid) => {
      const c = find(cid);
      if (!c) return [];
      const list = turns.filter((t) => t.parent_id === pid && t.child_id === cid).map(strip);
      const detached = c.parent_id !== pid;
      const base = (detached && snaps.get(`${pid}:${cid}`)) || c;
      const status = detached
        ? list[list.length - 1]?.status === "error"
          ? "error"
          : "idle"
        : c.status;
      return [
        {
          child_id: cid,
          title: base.title,
          provider: base.provider,
          model: base.model,
          archived: base.archived,
          status,
          detached,
          turns: list,
        },
      ];
    });
  }

  function answer(cmd: Command): Reply | null {
    switch (cmd.type) {
      case "get_collab_turn_events": {
        if (need(cmd.parent_id).parent_id !== null)
          throw mockError("invalid_input", "目标会话不是顶层主会话");
        const turn = turns.find(
          (t) =>
            t.parent_id === cmd.parent_id &&
            t.child_id === cmd.child_id &&
            t.turn_id === cmd.turn_id,
        );
        if (!turn) throw mockError("not_found");
        const detached = need(cmd.child_id).parent_id !== cmd.parent_id;
        const min = Math.max(turn.start_seq ?? 0, cmd.after_seq != null ? cmd.after_seq + 1 : 0);
        if ((detached && turn.end_seq === null) || (turn.end_seq !== null && min > turn.end_seq)) {
          return { type: "collab_turn_events", events: [], has_more: false };
        }
        const evs = deps.history.filter(
          (e) =>
            e.session_id === cmd.child_id &&
            e.seq >= min &&
            (turn.end_seq === null || e.seq <= turn.end_seq),
        );
        const limit = Math.min(499, Math.max(1, cmd.limit ?? 200));
        return {
          type: "collab_turn_events",
          events: evs.slice(0, limit),
          has_more: evs.length > limit,
        };
      }
      case "detach_session": {
        const s = need(cmd.session_id);
        if (s.archived) throw mockError("session_archived");
        if (!s.parent_id) throw mockError("invalid_input", "仅未归档子会话可单独继续");
        snaps.set(`${s.parent_id}:${s.id}`, {
          title: s.title,
          provider: s.provider,
          model: s.model,
          archived: s.archived,
        });
        closeTurns(s.parent_id, s.id, lastSeq(s.id));
        deps.patch(s.id, { parent_id: null });
        return { type: "session", ...s };
      }
      case "interrupt_session":
      case "interrupt_session_all": {
        const s = need(cmd.session_id);
        if (s.archived) throw mockError("session_archived");
        let n = stopOne(s, s.parent_id) ? 1 : 0;
        if (cmd.type === "interrupt_session_all" && !s.parent_id) {
          for (const c of deps.sessions)
            if (c.parent_id === s.id && !c.archived && stopOne(c, s.id)) n += 1;
        }
        if (n === 0) throw mockError("session_idle");
        return { type: "ok" };
      }
      case "archive_session": {
        const s = need(cmd.session_id);
        if (s.parent_id !== null) throw mockError("invalid_input", "子会话随主会话一起归档或恢复");
        if (cmd.archived !== s.archived) {
          const p = {
            archived: cmd.archived,
            status: "idle" as const,
            unread: false,
            ...(cmd.archived ? { pinned_at: null } : {}),
          };
          for (const t of [
            s,
            ...deps.sessions.filter((c) => c.parent_id === s.id && c.archived !== cmd.archived),
          ]) {
            if (cmd.archived) stopOne(t, t.parent_id);
            deps.patch(t.id, p);
          }
          if (cmd.archived) closeTurns(s.id);
        }
        return { type: "session", ...s };
      }
      default:
        return null;
    }
  }

  return { listChildren, answer };
}
