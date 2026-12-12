// 显式协作模拟场景（?scenario=collaboration）：4 项 8 轮与冻结协作控制契约。

import type {
  CollabChild,
  CollabTurn,
  Command,
  Event,
  EventEnvelope,
  ProviderKind,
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
  find: (id: string) => Session | undefined;
  push: (sid: string | null, event: Event) => number;
  patch: (id: string, partial: Partial<Session>) => void;
  stop: (id: string) => boolean;
}

export interface MockCollab {
  listChildren(parentId: string): CollabChild[];
  answer(command: Command): Reply | null;
}

export function resolveMockScenario(explicit?: MockScenario): MockScenario {
  if (explicit) return explicit;
  try {
    const q = new URLSearchParams(globalThis.location?.search ?? "").get("scenario");
    return q === "collaboration" ? "collaboration" : "default";
  } catch {
    return "default";
  }
}

const isBusy = (s: Session) => s.status === "running" || s.status === "waiting_approval";
const strip = (t: CollabTurn): CollabTurn => ({ ...t, summary: null, error: null });

const doneEv = (
  id: string,
  ok: boolean,
  interrupted: boolean,
  provider: ProviderKind,
  model: string,
  detail?: string,
): Event => ({
  type: "turn_finished",
  turn_id: id,
  ok,
  interrupted,
  duration_ms: 3_200,
  wait_ms: 0,
  model,
  provider,
  usage: null,
  error: detail ? { code: "turn_failed", detail } : null,
});

function roundEvs(
  tid: string,
  r: number,
  title: string,
  text: string,
  p: ProviderKind,
  m: string,
  st: CollabTurn["status"],
): Event[] {
  const base: Event[] = [
    { type: "turn_started", turn_id: tid, kind: "chat" },
    { type: "tool_started", call_id: `${tid}-sh`, name: "shell", input_summary: `check r${r}` },
  ];
  if (st === "running") return [...base, { type: "text_delta", text }];
  const ok = st === "done";
  return [
    ...base,
    { type: "tool_finished", call_id: `${tid}-sh`, ok, output_summary: ok ? "ok" : "failed" },
    { type: "text_delta", text: `第 ${r} 轮（${title}）：${text}` },
    doneEv(tid, ok, st === "interrupted", p, m, ok ? undefined : "焦点回归校验失败"),
  ];
}

export function createMockCollab(deps: MockCollabDeps, scenario: MockScenario): MockCollab {
  const turns: CollabTurn[] = [];
  const snaps = new Map<string, Pick<Session, "title" | "provider" | "model" | "archived">>();
  const need = (id: string) => {
    const s = deps.find(id);
    if (!s) throw mockError("not_found");
    return s;
  };
  const lastSeq = (sid: string) =>
    deps.history.reduce((max, e) => (e.session_id === sid ? Math.max(max, e.seq) : max), 0);
  const emitTurn = (t: CollabTurn) =>
    deps.push(t.parent_id, { type: "collab_turn_updated", turn: strip(t) });

  function addTurn(
    cid: string,
    tid: string,
    round: number,
    status: CollabTurn["status"],
    handled: number | null,
    evs: Event[],
    ts: number,
  ) {
    const seqs = evs.map((ev) => deps.push(cid, ev));
    turns.push({
      turn_id: tid,
      parent_id: COLLAB_PARENT_ID,
      child_id: cid,
      round,
      status,
      start_seq: seqs[0] ?? null,
      end_seq: status === "running" ? null : (seqs[seqs.length - 1] ?? null),
      summary: null,
      error: null,
      handled_at: handled,
      created_at: ts,
      finished_at: status === "running" ? null : ts + 4_000,
    });
  }

  if (scenario === "collaboration") {
    const ago = (m: number) => Date.now() - m * 60_000;
    deps.sessions.unshift(
      makeSession({
        id: COLLAB_PARENT_ID,
        title: "多端协作发布联调",
        provider: "codex",
        model: "gpt-5.6-sol",
        unread: true,
        context_used: 48_600,
        updated_at: ago(1),
      }),
    );
    const pEvs: Event[] = [
      { type: "user_message", text: "并行检查四块联调项，完成后汇总结论。", images: [] },
      { type: "turn_started", turn_id: "cp-1", kind: "chat" },
      { type: "text_delta", text: "已分派 4 项协作任务，正在汇总各轮核验结果。" },
      doneEv("cp-1", true, false, "codex", "gpt-5.6-sol · medium"),
    ];
    pEvs.forEach((ev) => deps.push(COLLAB_PARENT_ID, ev));
    const specs: Array<
      [string, ProviderKind, string, Session["status"], CollabTurn["status"], boolean, string]
    > = [
      ["协议与接口核对", "claude", "sonnet", "idle", "done", true, "已核对协作快照与分页边界。"],
      [
        "手机视口交互检查",
        "cursor",
        "grok-4.7",
        "idle",
        "done",
        false,
        "窄屏展开与停止不遮挡输入区。",
      ],
      [
        "桌面快捷键与焦点复核",
        "agy",
        "gemini-4-neon",
        "error",
        "error",
        false,
        "切回主会话后焦点未恢复。",
      ],
      [
        "归档与断连恢复压测",
        "codex",
        "gpt-5.6-mini",
        "running",
        "running",
        false,
        "正在复核断连补齐与独立继续...",
      ],
    ];
    specs.forEach(([title, provider, model, status, r2, handled, text], i) => {
      const id = `s-collab-${i + 1}`;
      const ts = ago(12 - i);
      deps.sessions.push(
        makeSession({
          id,
          parent_id: COLLAB_PARENT_ID,
          title,
          provider,
          model,
          status,
          unread: false,
          updated_at: ago(2 + i),
        }),
      );
      addTurn(
        id,
        `ct-${i + 1}-1`,
        1,
        "done",
        ts + 5_000,
        roundEvs(`ct-${i + 1}-1`, 1, title, "基线正常。", provider, model, "done"),
        ts,
      );
      addTurn(
        id,
        `ct-${i + 1}-2`,
        2,
        r2,
        handled ? ts + 15_000 : null,
        roundEvs(`ct-${i + 1}-2`, 2, title, text, provider, model, r2),
        ts + 10_000,
      );
    });
  }

  function closeTurns(parentId: string, childId?: string, cutoff?: number) {
    const now = Date.now();
    for (const t of turns) {
      if (t.parent_id !== parentId || (childId && t.child_id !== childId)) continue;
      if (t.status === "running" || t.end_seq === null) {
        Object.assign(t, {
          status: "interrupted",
          end_seq: cutoff ?? lastSeq(t.child_id),
          finished_at: now,
          handled_at: t.handled_at ?? now,
        });
        emitTurn(t);
      } else if (t.handled_at === null) {
        t.handled_at = now;
        emitTurn(t);
      }
    }
  }

  function interruptOne(s: Session, parentId: string | null): boolean {
    const hadRun = deps.stop(s.id);
    if (!hadRun && !isBusy(s)) return false;
    if (!hadRun) {
      const open = parentId
        ? turns.find(
            (t) =>
              t.parent_id === parentId &&
              t.child_id === s.id &&
              (t.status === "running" || t.end_seq === null),
          )
        : undefined;
      if (open) {
        const now = Date.now();
        Object.assign(open, {
          status: "interrupted",
          end_seq: deps.push(s.id, doneEv(open.turn_id, false, true, s.provider, s.model)),
          finished_at: now,
          handled_at: open.handled_at ?? now,
        });
        emitTurn(open);
      }
      deps.patch(s.id, { status: "idle", unread: false });
    }
    return true;
  }

  function listChildren(parentId: string): CollabChild[] {
    const ids = new Set<string>([
      ...deps.sessions.filter((s) => s.parent_id === parentId).map((s) => s.id),
      ...turns.filter((t) => t.parent_id === parentId).map((t) => t.child_id),
    ]);
    return [...ids].flatMap((cid) => {
      const c = deps.find(cid);
      if (!c) return [];
      const list = turns.filter((t) => t.parent_id === parentId && t.child_id === cid).map(strip);
      const detached = c.parent_id !== parentId;
      const snap = detached ? snaps.get(`${parentId}:${cid}`) : undefined;
      const last = list[list.length - 1];
      return [
        {
          child_id: cid,
          title: snap?.title ?? c.title,
          provider: snap?.provider ?? c.provider,
          model: snap?.model ?? c.model,
          status: detached ? (last?.status === "error" ? "error" : "idle") : c.status,
          detached,
          archived: snap?.archived ?? c.archived,
          turns: list,
        },
      ];
    });
  }

  function answer(command: Command): Reply | null {
    switch (command.type) {
      case "get_collab_turn_events": {
        if (need(command.parent_id).parent_id !== null)
          throw mockError("invalid_input", "目标会话不是顶层主会话");
        const turn = turns.find(
          (t) =>
            t.parent_id === command.parent_id &&
            t.child_id === command.child_id &&
            t.turn_id === command.turn_id,
        );
        if (!turn) throw mockError("not_found", `协作轮次不存在: ${command.turn_id}`);
        const detached = need(command.child_id).parent_id !== command.parent_id;
        const readable =
          turn.end_seq !== 0 &&
          (detached || turn.status !== "running" ? turn.end_seq !== null : turn.start_seq !== null);
        const after = command.after_seq ?? null;
        const minSeq =
          turn.start_seq !== null && after !== null
            ? Math.max(turn.start_seq, after + 1)
            : (turn.start_seq ?? (after !== null ? after + 1 : null));
        if (!readable || (minSeq !== null && turn.end_seq !== null && minSeq > turn.end_seq)) {
          return { type: "collab_turn_events", events: [], has_more: false };
        }
        const raw = deps.history.filter(
          (e) =>
            e.session_id === command.child_id &&
            (minSeq === null || e.seq >= minSeq) &&
            (turn.end_seq === null || e.seq <= turn.end_seq),
        );
        const bounded: EventEnvelope[] =
          turn.end_seq !== null || turn.start_seq === null ? raw : [];
        if (turn.end_seq === null && turn.start_seq !== null) {
          for (const env of raw) {
            if (env.event.type === "turn_started" && env.event.turn_id !== turn.turn_id) break;
            bounded.push(env);
            if (env.event.type === "turn_finished" && env.event.turn_id === turn.turn_id) break;
          }
        }
        const limit = Math.min(499, Math.max(1, command.limit ?? 200));
        return {
          type: "collab_turn_events",
          events: bounded.slice(0, limit),
          has_more: bounded.length > limit,
        };
      }
      case "detach_session": {
        const s = need(command.session_id);
        if (s.archived) throw mockError("session_archived");
        if (!s.parent_id) throw mockError("invalid_input", "仅未归档子会话可单独继续");
        const pid = s.parent_id;
        const openStart = turns
          .filter(
            (t) =>
              t.parent_id === pid &&
              t.child_id === s.id &&
              (t.status === "running" || t.end_seq === null),
          )
          .reduce((a, t) => Math.max(a, t.start_seq ?? 0), 0);
        snaps.set(`${pid}:${s.id}`, {
          title: s.title,
          provider: s.provider,
          model: s.model,
          archived: s.archived,
        });
        closeTurns(pid, s.id, Math.max(lastSeq(s.id), openStart));
        deps.patch(s.id, { parent_id: null });
        return { type: "session", ...s };
      }
      case "interrupt_session":
      case "interrupt_session_all": {
        const s = need(command.session_id);
        if (s.archived) throw mockError("session_archived");
        let n = interruptOne(s, s.parent_id) ? 1 : 0;
        if (command.type === "interrupt_session_all" && s.parent_id === null) {
          for (const c of deps.sessions)
            if (c.parent_id === s.id && !c.archived && interruptOne(c, s.id)) n += 1;
        }
        if (n === 0) throw mockError("session_idle");
        return { type: "ok" };
      }
      case "archive_session": {
        const s = need(command.session_id);
        if (s.parent_id !== null)
          throw mockError(
            "invalid_input",
            command.archived
              ? "子会话随主会话一起归档，不能单独归档"
              : "子会话随主会话一起恢复，不能单独恢复",
          );
        if (command.archived !== s.archived) {
          if (command.archived) interruptOne(s, null);
          deps.patch(s.id, {
            archived: command.archived,
            status: "idle",
            unread: false,
            ...(command.archived ? { pinned_at: null } : {}),
          });
          for (const c of deps.sessions) {
            if (c.parent_id !== s.id || c.archived === command.archived) continue;
            if (command.archived) interruptOne(c, s.id);
            deps.patch(c.id, {
              archived: command.archived,
              status: "idle",
              unread: false,
              ...(command.archived ? { pinned_at: null } : {}),
            });
          }
          if (command.archived) closeTurns(s.id);
        }
        return { type: "session", ...s };
      }
      default:
        return null;
    }
  }

  return { listChildren, answer };
}
