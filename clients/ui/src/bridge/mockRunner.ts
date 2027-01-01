// 浏览器模拟桥的对话轮次执行器：处理流式回复、审批等待、插队与消息排队。

import { sliceUtf16Safe } from "../lib/format";
import type { Event, ImageAttachment, QueuedMessage, Reply, Session } from "../protocol";
import { PROVIDERS, turnDoneEvent } from "./mockData";

type PendingEvent = Extract<Event, { type: "approval_requested" | "question_requested" }>;

interface MockRun {
  pending?: PendingEvent;
  snapshot: Session;
  waitMs: number;
  turnId: string;
  stopped: boolean;
  resolve: ((answer: string | null) => void) | null;
  promoted: QueuedMessage[];
}

interface MockRunnerDeps {
  find: (id: string) => Session | undefined;
  need: (id: string) => Session;
  patch: (id: string, partial: Partial<Session>) => void;
  push: (sid: string | null, event: Event) => number;
  queues: Map<string, QueuedMessage[]>;
  setQueue: (sid: string, list: QueuedMessage[]) => void;
}

const tick = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

export function createMockRunner({ find, need, patch, push, queues, setQueue }: MockRunnerDeps) {
  let itemSeq = 0;
  const runs = new Map<string, MockRun>();

  const stop = (sid: string): boolean => {
    const run = runs.get(sid);
    if (!run) return false;
    run.stopped = true;
    run.resolve?.(null);
    return true;
  };

  async function wait(sid: string, run: MockRun, event: PendingEvent): Promise<string | null> {
    const start = Date.now();
    run.pending = event;
    patch(sid, { status: "waiting_approval" });
    const res = await new Promise<string | null>((resolve) => {
      run.resolve = resolve;
      push(sid, event);
    });
    run.waitMs += Date.now() - start;
    run.resolve = null;
    delete run.pending;
    if (!run.stopped) patch(sid, { status: "running" });
    return res;
  }

  async function turn(sid: string, text: string) {
    const started = Date.now();
    const turnId = `t${started}-${++itemSeq}`;
    const run: MockRun = {
      turnId,
      stopped: false,
      resolve: null,
      snapshot: { ...need(sid) },
      waitMs: 0,
      promoted: [],
    };
    runs.set(sid, run);
    patch(sid, { status: "running", unread: false });
    push(sid, { type: "turn_started", turn_id: turnId, kind: "chat" });
    await tick(20);
    let ok = true;
    if (!run.stopped && find(sid)?.permission === "ask") {
      ok =
        (await wait(sid, run, {
          type: "approval_requested",
          request: {
            id: `ap${started}-${++itemSeq}`,
            session_id: sid,
            tool_name: "shell",
            summary: "ls -la",
            detail: "需审批",
            created_at: Date.now(),
          },
        })) === "allow";
    }
    if (!run.stopped && text.includes("问我")) {
      await wait(sid, run, {
        type: "question_requested",
        request: {
          id: `q${started}-${++itemSeq}`,
          session_id: sid,
          items: [
            {
              id: "q-0",
              prompt: "继续？",
              options: [{ id: "a", label: "继续" }],
              multi_select: false,
              required: false,
              allow_text: true,
            },
          ],
          deferred: false,
          awaiting_parent: false,
          created_at: Date.now(),
        },
      });
    }
    if (!run.stopped) {
      push(sid, { type: "text_delta", text: ok ? `收到：${text.slice(0, 40)}` : "已跳过该命令。" });
    }
    finish(sid, run, turnId, started);
  }

  function finish(sid: string, run: MockRun, turnId: string, started: number) {
    runs.delete(sid);
    const s = find(sid);
    const used = (s?.context_used ?? 0) + 2600;
    push(sid, { type: "context_updated", used, limit: s?.context_limit ?? 0 });
    push(
      sid,
      turnDoneEvent(turnId, run.snapshot, {
        ok: !run.stopped,
        interrupted: run.stopped,
        durationMs: Math.max(0, Date.now() - started - run.waitMs),
        waitMs: run.waitMs,
      }),
    );
    patch(sid, { status: "idle", context_used: used, unread: !run.stopped && !s?.parent_id });
    if (!s || s.archived) return;
    const promotedNext = run.promoted.shift();
    if (run.promoted.length > 0) {
      setQueue(sid, [...run.promoted, ...(queues.get(sid) ?? [])]);
    }
    const next = promotedNext ?? (run.stopped ? undefined : queues.get(sid)?.shift());
    if (!next) return;
    if (!promotedNext) push(sid, { type: "queue_updated", queue: [...(queues.get(sid) ?? [])] });
    startTurn(sid, next.text, next.images);
  }

  function startTurn(sid: string, text: string, images: ImageAttachment[]) {
    const s = find(sid);
    if (s && !s.title) {
      patch(sid, {
        title: sliceUtf16Safe((text || images[0]?.name || "").replace(/\s+/g, " "), 18),
      });
    }
    push(sid, { type: "user_message", text, images });
    void turn(sid, text);
  }

  function send(sid: string, text: string, images: ImageAttachment[], steer: boolean): Reply {
    const run = runs.get(sid);
    if (!run) {
      startTurn(sid, text, images);
      return { type: "message_accepted", queued: false, queue_id: null };
    }
    const session = find(sid);
    if (
      steer &&
      session?.status === "running" &&
      !run.stopped &&
      PROVIDERS.find((p) => p.kind === session.provider)?.native_steer
    ) {
      push(sid, { type: "user_steered", turn_id: run.turnId, text, images });
      return { type: "message_accepted", queued: false, queue_id: null };
    }
    const item = { id: `q${Date.now()}-${++itemSeq}`, text, images, queued_at: Date.now() };
    setQueue(sid, [...(queues.get(sid) ?? []), item]);
    return { type: "message_accepted", queued: true, queue_id: item.id };
  }

  return { runs, stop, send };
}
