// 浏览器模拟桥的对话轮次执行器：处理流式思考/正文输出、审批与提问等待及消息排队。

import type { Event, ImageAttachment, QueuedMessage, Reply, Session } from "../protocol";
import {
  DEMO_QUESTION_ITEMS,
  DEMO_REPLY_OK,
  DEMO_USAGE,
  PROVIDERS,
  turnDoneEvent,
} from "./mockData";

export type PendingEvent = Extract<Event, { type: "approval_requested" | "question_requested" }>;

export interface MockRun {
  pending?: PendingEvent;
  snapshot: Session;
  waitMs: number;
  turnId: string;
  stopped: boolean;
  resolve: ((answer: string | null) => void) | null;
  promoted?: QueuedMessage;
}

interface MockRunnerDeps {
  find: (id: string) => Session | undefined;
  need: (id: string) => Session;
  patch: (id: string, partial: Partial<Session>) => void;
  push: (sid: string | null, event: Event) => number;
  queues: Map<string, QueuedMessage[]>;
  setQueue: (sid: string, list: QueuedMessage[]) => void;
}

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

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

  async function stream(
    sid: string,
    run: MockRun,
    type: "text_delta" | "thinking_delta",
    text: string,
  ) {
    for (let i = 0; i < text.length && !run.stopped; i += 4) {
      push(sid, { type, text: text.slice(i, i + 4) });
      await sleep(30);
    }
  }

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
    itemSeq += 1;
    const turnId = `t${started}-${itemSeq}`;
    const run: MockRun = {
      turnId,
      stopped: false,
      resolve: null,
      snapshot: { ...need(sid) },
      waitMs: 0,
    };
    runs.set(sid, run);
    patch(sid, { status: "running", unread: false });
    push(sid, { type: "turn_started", turn_id: turnId, kind: "chat" });
    await stream(sid, run, "thinking_delta", `用户说「${text.slice(0, 20)}」。先看一下当前目录。`);

    let ok = true;
    if (!run.stopped && find(sid)?.permission === "ask") {
      itemSeq += 1;
      const req = {
        id: `ap${started}-${itemSeq}`,
        session_id: sid,
        tool_name: "shell",
        summary: "ls -la",
        detail: "当前为需审批模式",
        created_at: Date.now(),
      };
      ok = (await wait(sid, run, { type: "approval_requested", request: req })) === "allow";
    }
    if (!run.stopped && ok) {
      push(sid, {
        type: "tool_started",
        call_id: `${turnId}-ls`,
        name: "shell",
        input_summary: "ls -la",
      });
      await sleep(400);
      push(sid, {
        type: "tool_finished",
        call_id: `${turnId}-ls`,
        ok: true,
        output_summary: "Cargo.toml\ncrates\nclients\ndocs",
      });
    }
    if (!run.stopped && text.includes("问我")) {
      itemSeq += 1;
      const req = {
        id: `q${started}-${itemSeq}`,
        session_id: sid,
        items: DEMO_QUESTION_ITEMS,
        deferred: false,
        awaiting_parent: false,
        created_at: Date.now(),
      };
      const reply = await wait(sid, run, { type: "question_requested", request: req });
      await stream(sid, run, "text_delta", `收到：${reply ?? ""}。\n\n`);
    }
    await stream(
      sid,
      run,
      "text_delta",
      ok ? DEMO_REPLY_OK : "好的，已跳过该命令，**没有执行任何操作**。",
    );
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
        usage: DEMO_USAGE,
      }),
    );
    patch(sid, { status: "idle", context_used: used, unread: !run.stopped && !s?.parent_id });
    const next = run.promoted ?? (run.stopped ? undefined : queues.get(sid)?.shift());
    if (!next) return;
    if (!run.promoted) push(sid, { type: "queue_updated", queue: [...(queues.get(sid) ?? [])] });
    startTurn(sid, next.text, next.images);
  }

  function startTurn(sid: string, text: string, images: ImageAttachment[]) {
    const s = find(sid);
    if (s && !s.title)
      patch(sid, { title: (text || images[0]?.name || "").replace(/\s+/g, " ").slice(0, 18) });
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
    itemSeq += 1;
    const item = { id: `q${Date.now()}-${itemSeq}`, text, images, queued_at: Date.now() };
    setQueue(sid, [...(queues.get(sid) ?? []), item]);
    return { type: "message_accepted", queued: true, queue_id: item.id };
  }

  return { runs, stop, send };
}
