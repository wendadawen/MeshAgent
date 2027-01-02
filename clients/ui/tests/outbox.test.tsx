// 发送的本地即时反馈与按发送键核销：断言用户看得见的对话、排队栏与输入框内容。
import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type {
  Command,
  EventEnvelope,
  ImageAttachment,
  QueuedMessage,
  Reply,
  Session,
} from "../src/protocol";
import { selectSession, send } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { flushPersistedDrafts } from "../src/state/draftPersistence";
import { ensureLoaded } from "../src/state/sessionLoad";
import { usePendingQueue, usePendingSends } from "../src/state/pendingSends";
import { useMesh } from "../src/state/store";
import { draftOf, setDraft, syncDraftText } from "../src/state/ui";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import {
  deferred,
  resetMeshState,
  testDetail,
  testEnvelope,
  testSession,
  type Deferred,
} from "./fixtures/domain";
import { savedDraftText } from "./fixtures/drafts";

type Send = Extract<Command, { type: "send_message" }>;
let stop: (() => void) | null = null;
beforeEach(() => {
  window.localStorage.clear();
  resetMeshState();
});
afterEach(() => {
  stop?.();
  stop = null;
});

async function boot(
  session: Session,
  history: () => EventEnvelope[] = () => [],
  queue: () => QueuedMessage[] = () => [],
) {
  const sends: Array<{ cmd: Send; reply: Deferred<Reply> }> = [];
  const t = createTestBridge({
    listHubs: async () => [testHub("h", "H")],
    getHubState: async () => testConnectedState("h", "H", { latestSeq: 10, connGen: 1 }),
    invoke: async (_h, c): Promise<Reply> => {
      if (c.type === "send_message") {
        const reply = deferred<Reply>();
        sends.push({ cmd: c, reply });
        return reply.promise;
      }
      if (c.type === "get_session") return testDetail(session, history(), { queue: queue() });
      return defaultHubReply(c, { sessions: [session], name: "H" });
    },
  });
  stop = startConnection(t.bridge);
  await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));
  selectSession(session.id);
  await waitFor(() => expect(useMesh.getState().timelines[session.id]?.loaded).toBe(true));
  const push = (...envelopes: EventEnvelope[]) =>
    act(() => t.emit({ kind: "envelope_batch", hubId: "h", envelopes }));
  const flow = renderHook(() => usePendingSends(session.id));
  const tray = renderHook(() => usePendingQueue(session.id));
  const visible = () => ({
    flow: [
      ...(useMesh.getState().timelines[session.id]?.entries ?? []).flatMap((e) =>
        e.kind === "user"
          ? [e.text]
          : e.kind === "turn"
            ? e.parts.flatMap((p) => (p.kind === "steer" ? [p.text] : []))
            : [],
      ),
      ...flow.result.current.map((x) => `待发:${x.text}`),
    ],
    tray: [
      ...(useMesh.getState().queues[session.id] ?? []).map((q) => q.text),
      ...tray.result.current.map((x) => `待发:${x.text}`),
    ],
    input: draftOf(session.id).text,
  });
  const submit = async (text: string, steer = false) => {
    setDraft(session.id, { text, images: [] });
    const draft = draftOf(session.id);
    let done!: Promise<boolean>;
    act(() => {
      done = send(session.id, draft.text, draft.images, steer, draft);
    });
    await waitFor(() => expect(sends.at(-1)?.cmd.text).toBe(text));
    return { done, ...sends.at(-1)! };
  };
  return { push, visible, submit, sends };
}

const userMessage = (seq: number, text: string, send_key?: string) =>
  testEnvelope(seq, "s", { type: "user_message", text, images: [], send_key });
const queueOf = (seq: number, queue: QueuedMessage[]) =>
  testEnvelope(seq, "s", { type: "queue_updated", queue });
const timeout = { code: "timeout", detail: "" };

describe("发送与核销", () => {
  it("超时后 Hub 推回同一条消息：对话里只有一条，输入框与磁盘都不留原文，之后续写的内容保留", async () => {
    const h = await boot(testSession({ id: "s" }));
    const first = await h.submit("你好");
    expect(h.visible()).toEqual({ flow: ["待发:你好"], tray: [], input: "" });
    first.reply.reject(timeout);
    await act(() => first.done);
    expect(h.visible()).toEqual({ flow: [], tray: [], input: "你好" });
    syncDraftText("s", "你好\n再补一句");

    h.push(userMessage(11, "你好", "other-device"));
    expect(h.visible()).toEqual({ flow: ["你好"], tray: [], input: "你好\n再补一句" });
    h.push(userMessage(12, "你好", first.cmd.idempotency_key));
    await waitFor(() =>
      expect(h.visible()).toEqual({ flow: ["你好", "你好"], tray: [], input: "再补一句" }),
    );
    flushPersistedDrafts();
    expect(savedDraftText("h", "s")).toBe("再补一句");
  });

  it("消息先推回、回包随后才超时：算发送成功，不回填也不报错", async () => {
    const h = await boot(testSession({ id: "s" }));
    const first = await h.submit("你好");
    h.push(userMessage(11, "你好", first.cmd.idempotency_key));
    first.reply.reject(timeout);
    await act(async () => expect(await first.done).toBe(true));
    expect(h.visible()).toEqual({ flow: ["你好"], tray: [], input: "" });
    expect(useMesh.getState().toasts).toEqual([]);
  });

  it("历史还没加载完就发消息：待发消息一直可见，加载完由真实消息接替，同文的旧消息不受影响", async () => {
    let history = [userMessage(1, "你好")];
    const h = await boot(testSession({ id: "s" }), () => history);
    act(() =>
      useMesh.setState((s) => ({
        timelines: { s: { ...s.timelines.s!, loaded: false, entries: [], lastSeq: 0 } },
      })),
    );
    const first = await h.submit("你好");
    const real = userMessage(11, "你好", first.cmd.idempotency_key);
    h.push(real);
    first.reply.resolve({ type: "message_accepted", queued: false });
    await act(() => first.done);
    expect(h.visible().flow).toEqual(["待发:你好"]);
    history = [...history, real];
    await act(() => ensureLoaded("s"));
    expect(h.visible().flow).toEqual(["你好", "你好"]);
  });

  it("未确认时原样重发沿用同一个键，改过字则换新键", async () => {
    const h = await boot(testSession({ id: "s" }));
    const first = await h.submit("你好");
    first.reply.reject(timeout);
    await act(() => first.done);
    const same = await h.submit("你好");
    expect(same.cmd.idempotency_key).toBe(first.cmd.idempotency_key);
    same.reply.reject(timeout);
    await act(() => same.done);
    const edited = await h.submit("你好呀");
    expect(edited.cmd.idempotency_key).not.toBe(first.cmd.idempotency_key);
    edited.reply.resolve({ type: "message_accepted", queued: false });
    await act(() => edited.done);
  });

  it("排队的消息超时后只能从重拉结果里得知已收到：原文同样从输入框收回", async () => {
    let queue: QueuedMessage[] = [];
    const history = [testEnvelope(1, "s", { type: "turn_started", turn_id: "t1", kind: "chat" })];
    const h = await boot(
      testSession({ id: "s", status: "running" }),
      () => history,
      () => queue,
    );
    const first = await h.submit("排队的");
    first.reply.reject(timeout);
    await act(() => first.done);
    expect(h.visible().input).toBe("排队的");
    queue = [{ id: "q1", text: "排队的", images: [], send_key: first.cmd.idempotency_key }];
    history.push(testEnvelope(12, "s", { type: "text_delta", text: "流式输出" }));
    act(() =>
      useMesh.setState((s) => ({ timelines: { s: { ...s.timelines.s!, loaded: false } } })),
    );
    await act(() => ensureLoaded("s"));
    expect(h.visible()).toEqual({ flow: [], tray: ["排队的"], input: "" });
  });

  it("忙时排队与插话点下即见，Hub 确认后各由真实条目接替且不重复", async () => {
    const h = await boot(testSession({ id: "s", status: "running" }), () => [
      testEnvelope(1, "s", { type: "turn_started", turn_id: "t1", kind: "chat" }),
    ]);
    const queued = await h.submit("排队的");
    expect(h.visible()).toEqual({ flow: [], tray: ["待发:排队的"], input: "" });
    const item = { id: "q1", text: "排队的", images: [], send_key: queued.cmd.idempotency_key };
    h.push(queueOf(11, [item]));
    await waitFor(() => expect(h.visible().tray).toEqual(["排队的"]));
    queued.reply.resolve({ type: "message_accepted", queued: true });
    await act(() => queued.done);
    expect(h.visible()).toEqual({ flow: [], tray: ["排队的"], input: "" });

    const steer = await h.submit("插一句", true);
    expect(h.visible().flow).toEqual(["待发:插一句"]);
    h.push(
      testEnvelope(12, "s", {
        type: "user_steered",
        turn_id: "t1",
        text: "插一句",
        images: [],
        send_key: steer.cmd.idempotency_key,
      }),
    );
    await waitFor(() => expect(h.visible().flow).toEqual(["插一句"]));
    steer.reply.resolve({ type: "message_accepted", queued: false });
    await act(() => steer.done);

    // 驱动不支持插话时 Hub 改为排队，待发消息跟着换到排队栏。
    const fallback = await h.submit("插不进去", true);
    fallback.reply.resolve({ type: "message_accepted", queued: true });
    await act(() => fallback.done);
    expect(h.visible()).toEqual({
      flow: ["插一句"],
      tray: ["排队的", "待发:插不进去"],
      input: "",
    });
  });

  it("停止时模型还没看到的插话退回输入框，已看到的不退；别的设备发的不动", async () => {
    const h = await boot(testSession({ id: "s", status: "running" }), () => [
      testEnvelope(1, "s", { type: "turn_started", turn_id: "t1", kind: "chat" }),
    ]);
    const steered = async (seq: number, text: string) => {
      const sent = await h.submit(text, true);
      const send_key = sent.cmd.idempotency_key ?? "";
      h.push(
        testEnvelope(seq, "s", { type: "user_steered", turn_id: "t1", text, images: [], send_key }),
      );
      sent.reply.resolve({ type: "message_accepted", queued: false });
      await act(() => sent.done);
      return send_key;
    };
    await steered(11, "看到了");
    const unseen = [await steered(12, "没看到一"), await steered(13, "没看到二")];
    syncDraftText("s", "正在写");
    h.push(
      testEnvelope(14, "s", {
        type: "turn_finished",
        turn_id: "t1",
        ok: false,
        interrupted: true,
        error: null,
        duration_ms: 1,
        wait_ms: 0,
        model: null,
        provider: null,
        usage: null,
        unseen_steers: ["other-device", ...unseen],
      }),
    );
    await waitFor(() => expect(h.visible().input).toBe("没看到一\n没看到二\n正在写"));
    const turn = useMesh.getState().timelines.s!.entries.find((e) => e.kind === "turn");
    expect(
      turn?.kind === "turn" &&
        turn.parts.flatMap((p) => (p.kind === "steer" && p.unseen ? [p.text] : [])),
    ).toEqual(["没看到一", "没看到二"]);
  });

  it("图片还在压缩就点发送：文字立即可见，图片就绪后才发出，后发的文字不抢先", async () => {
    const h = await boot(testSession({ id: "s" }));
    const img = { name: "a.png", mime_type: "image/png", data_base64: "AAAA" };
    const images = deferred<ImageAttachment[]>();
    setDraft("s", { text: "看图", images: [] });
    let first!: Promise<boolean>;
    let second!: Promise<boolean>;
    act(() => {
      first = send("s", "看图", images.promise, false, draftOf("s"));
      second = send("s", "接着说", []);
    });
    expect(h.visible()).toEqual({ flow: ["待发:看图", "待发:接着说"], tray: [], input: "" });
    await new Promise((r) => setTimeout(r));
    expect(h.sends).toEqual([]);
    images.resolve([img]);
    await waitFor(() => expect(h.sends.map((x) => x.cmd.text)).toEqual(["看图", "接着说"]));
    expect(h.sends[0]?.cmd.images).toEqual([img]);

    h.sends[0]!.reply.reject(timeout);
    h.sends[1]!.reply.resolve({ type: "message_accepted", queued: false });
    await act(() => Promise.all([first, second]));
    expect(draftOf("s")).toMatchObject({ text: "看图", images: [img] });
  });

  it("只有图片且全部处理失败：不发空消息，待发消息撤下；有文字则照发", async () => {
    const h = await boot(testSession({ id: "s" }));
    let sent!: Promise<boolean>;
    act(() => {
      sent = send("s", "", Promise.resolve([]));
    });
    await act(async () => expect(await sent).toBe(false));
    expect([h.sends, h.visible().flow]).toEqual([[], []]);
    act(() => {
      sent = send("s", "文字", Promise.reject(new Error("压缩失败")));
    });
    await waitFor(() => expect(h.sends[0]?.cmd).toMatchObject({ text: "文字", images: [] }));
    h.sends[0]!.reply.resolve({ type: "message_accepted", queued: false });
    await act(async () => expect(await sent).toBe(true));
  });
});
