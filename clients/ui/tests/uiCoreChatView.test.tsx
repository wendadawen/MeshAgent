// 对话与输入视图核心修复回归：撤回排队还原完整图片（P0-1）、等审批重连/加载失败可恢复（P1-D1）、
// 自动补页失败打破死循环（P1-D2）与失败轮次重试防双击（P2-13）。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubConnectionState } from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import type {
  Command,
  Event as MeshEvent,
  EventEnvelope,
  ImageAttachment,
  QueuedMessage,
  Reply,
  Session,
} from "../src/protocol";
import * as actions from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { usePrefs } from "../src/state/prefs";
import { loadingBuffers, restoreSessionList, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { TurnEntry } from "../src/state/types";
import { draftOf, setDraft } from "../src/state/ui";
import { ChatView } from "../src/views/chat/ChatView";
import { TurnFooter } from "../src/views/chat/TurnFooter";
import { Composer } from "../src/views/composer/Composer";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const HUB_A = testHub("hub-a", "Hub A", { lanUrls: ["ws://127.0.0.1:4132/ws"] });
const FULL_IMG: ImageAttachment = { name: "shot.png", mime_type: "image/png", data_base64: "QUFB" };
const STRIPPED_IMG: ImageAttachment = { name: "shot.png", mime_type: "image/png", data_base64: "" };

const sess = (id: string, title: string, extra?: Partial<Session>) =>
  makeSession({ id, title, provider: "claude", model: "sonnet", ...extra });

const env = (seq: number, session_id: string, event: MeshEvent): EventEnvelope => ({
  seq,
  ts: 10_000 + seq,
  session_id,
  event,
});

function detailOf(session: Session, events: EventEnvelope[], hasMore = false): Reply {
  return {
    type: "session_detail",
    session,
    events,
    has_more: hasMore,
    queue: [],
    pending_approvals: [],
    pending_questions: [],
  };
}

describe("对话与输入核心交互回归", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    loadingBuffers.clear();
    resetNotificationTarget();
    usePrefs.setState({ lastHubId: null, lastByHub: {} });
    useMesh.setState({
      hubs: [],
      hubId: null,
      connection: { state: "disconnected", reason: null },
      sessions: [],
      activeId: null,
      newChat: null,
      mode: "chat",
      narrowView: "chat",
      timelines: {},
      sessionLoadErrors: {},
      sessionLoadGen: 0,
      drafts: {},
      hubDrafts: {},
      queues: {},
      toasts: [],
      lastSeq: 0,
    });
  });

  afterEach(() => {
    cleanup();
    stopConn?.();
    stopConn = null;
    loadingBuffers.clear();
    resetNotificationTarget();
    vi.restoreAllMocks();
  });

  it("P0-1：撤回排队使用服务端 queued_message 完整图片并过滤空 base64，mock 返回完整消息", async () => {
    const s1 = sess("s1", "图片队列");
    const fullQueued: QueuedMessage = {
      id: "q1",
      text: "带图消息",
      images: [FULL_IMG],
      queued_at: 10,
    };
    const mixedQueued: QueuedMessage = {
      id: "q2",
      text: "过滤占位图",
      images: [STRIPPED_IMG, FULL_IMG],
      queued_at: 20,
    };
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [HUB_A],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: HUB_A.hubId,
          connection: testConnectedState("hub-a", "Hub A"),
        });
      },
      getHubState: async () => testConnectedState("hub-a", "Hub A"),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "cancel_queued_message") {
          return {
            type: "queued_message",
            message: cmd.queue_id === "q2" ? mixedQueued : fullQueued,
          };
        }
        return defaultHubReply(cmd, { name: "Hub A", sessions: [s1], providers: PROVIDERS });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    // 1. 队列缓存中仅剩空 base64 占位时，撤回从服务端 queued_message 恢复完整图片。
    useMesh.setState({
      queues: { s1: [{ id: "q1", text: "带图消息", images: [STRIPPED_IMG], queued_at: 10 }] },
    });
    const view = render(<Composer session={s1} />);
    fireEvent.click(screen.getByTitle("撤回并编辑"));
    await waitFor(() => expect(draftOf("s1")).toEqual({ text: "带图消息", images: [FULL_IMG] }));
    view.unmount();

    // 2. 服务端返回含空 base64 占位图的 queued_message 时自动过滤空图，不污染输入框。
    setDraft("s1", { text: "", images: [] });
    useMesh.setState({
      queues: {
        s1: [mixedQueued],
      },
    });
    render(<Composer session={s1} />);
    fireEvent.click(screen.getByTitle("撤回并编辑"));
    await waitFor(() => expect(draftOf("s1")).toEqual({ text: "过滤占位图", images: [FULL_IMG] }));

    // 3. mock 桥 cancel_queued_message 返回 queued_message（含完整原图）。
    const mockBridge = createMockBridge();
    await mockBridge.pairHub("ma1-mock-first");
    await mockBridge.connect(MOCK_HUB_ID);
    await mockBridge.invoke(MOCK_HUB_ID, {
      type: "send_message",
      session_id: "s-agy",
      text: "第一条占忙",
      images: [],
      steer: false,
      idempotency_key: "k-busy",
    });
    const queuedReply = await mockBridge.invoke(MOCK_HUB_ID, {
      type: "send_message",
      session_id: "s-agy",
      text: "第二条排队带图",
      images: [FULL_IMG],
      steer: false,
      idempotency_key: "k-q",
    });
    expect(queuedReply.type === "message_accepted" && queuedReply.queue_id).toBeTruthy();
    const queueId = queuedReply.type === "message_accepted" ? queuedReply.queue_id! : "";
    const cancelled = await mockBridge.invoke(MOCK_HUB_ID, {
      type: "cancel_queued_message",
      session_id: "s-agy",
      queue_id: queueId,
    });
    expect(cancelled).toEqual({
      type: "queued_message",
      message: expect.objectContaining({
        id: queueId,
        text: "第二条排队带图",
        images: [FULL_IMG],
      }),
    });
  });

  it("P1-D1：waiting_approval 在途重连自动重拉不白屏；首屏失败展示重试按钮且重试/重连均可恢复", async () => {
    const sWait = sess("s-wait", "审批会话", { status: "waiting_approval" });
    const req1 = deferred<Reply>();
    const req2 = deferred<Reply>();
    let getCount = 0;
    let failNext = false;
    let connState: HubConnectionState = testConnectedState("hub-a", "Hub A");
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [HUB_A],
      connect: async () => {
        connState = testConnectedState("hub-a", "Hub A");
        emit({ kind: "state_changed", hubId: HUB_A.hubId, connection: connState });
      },
      getHubState: async () => connState,
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "get_session" && cmd.session_id === "s-wait") {
          getCount += 1;
          if (failNext) {
            failNext = false;
            throw { code: "timeout", detail: "网关超时" };
          }
          if (getCount === 1) return req1.promise;
          if (getCount === 2) return req2.promise;
          return detailOf(sWait, [
            env(3, "s-wait", { type: "user_message", text: "重试成功消息", images: [] }),
          ]);
        }
        return defaultHubReply(cmd, { name: "Hub A", sessions: [sWait], providers: PROVIDERS });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));

    // 1. 在途 get_session 被 restoreSessionList 标记 stale：丢弃旧快照并自动重拉第 2 次。
    const pLoad = actions.ensureLoaded("s-wait");
    restoreSessionList([sWait]);
    req1.resolve(
      detailOf(sWait, [env(1, "s-wait", { type: "user_message", text: "旧快照", images: [] })]),
    );
    await waitFor(() => expect(getCount).toBe(2));
    expect(useMesh.getState().timelines["s-wait"]).toBeUndefined();
    req2.resolve(
      detailOf(sWait, [
        env(2, "s-wait", { type: "user_message", text: "新鲜审批快照", images: [] }),
      ]),
    );
    await pLoad;
    expect(useMesh.getState().timelines["s-wait"]?.loaded).toBe(true);
    expect(useMesh.getState().timelines["s-wait"]?.entries[0]).toMatchObject({
      kind: "user",
      text: "新鲜审批快照",
    });

    // 2. 首屏加载失败：展示失败提示与「重试」按钮，绝不永久白屏；点击重试恢复内容。
    failNext = true;
    useMesh.setState({ timelines: {}, activeId: "s-wait", sessionLoadErrors: {} });
    render(<ChatView narrow={false} collapsed={false} onExpand={() => undefined} />);
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("加载会话失败"));
    const retryBtn = screen.getByRole("button", { name: "重试" });
    fireEvent.click(retryBtn);
    await waitFor(() => expect(screen.getByText("重试成功消息")).toBeTruthy());

    // 3. 失败态下断线重连：自动清除错误并触发重拉。
    failNext = true;
    useMesh.setState({ timelines: {}, sessionLoadErrors: {} });
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("加载会话失败"));
    act(() => {
      connState = { state: "reconnecting", attempt: 1 };
      emit({ kind: "state_changed", hubId: HUB_A.hubId, connection: connState });
      connState = testConnectedState("hub-a", "Hub A");
      emit({ kind: "state_changed", hubId: HUB_A.hubId, connection: connState });
    });
    await waitFor(() => expect(screen.getByText("重试成功消息")).toBeTruthy());
  });

  it("P1-D2：不足一屏自动补页失败后停止循环，展示手动重试且点击重试可成功补页", async () => {
    const s1 = sess("s1", "短内容分页");
    let failFirst = true;
    let earlierCalls = 0;
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [HUB_A],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: HUB_A.hubId,
          connection: testConnectedState("hub-a", "Hub A"),
        });
      },
      getHubState: async () => testConnectedState("hub-a", "Hub A"),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "get_session_history") {
          earlierCalls += 1;
          if (failFirst) {
            failFirst = false;
            throw { code: "timeout", detail: "分页超时" };
          }
          return detailOf(
            s1,
            [env(5, "s1", { type: "user_message", text: "更早一页消息", images: [] })],
            false,
          );
        }
        return defaultHubReply(cmd, { name: "Hub A", sessions: [s1], providers: PROVIDERS });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));

    useMesh.setState({
      activeId: "s1",
      timelines: {
        s1: {
          ...EMPTY_TIMELINE,
          loaded: true,
          firstSeq: 10,
          lastSeq: 10,
          hasMore: true,
          entries: [{ kind: "user", key: "u10", ts: 10_010, text: "最新一条", images: [] }],
        },
      },
    });

    // 模拟滚动容器不足一屏（clientHeight = 600, scrollHeight = 200）。
    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(600);
    vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockReturnValue(200);

    render(<ChatView narrow={false} collapsed={false} onExpand={() => undefined} />);
    await waitFor(() => expect(useMesh.getState().timelines.s1?.loadEarlierFailed).toBe(true));
    // 失败后自动补页立即停止，不会再次调用。
    await Promise.resolve();
    await Promise.resolve();
    expect(earlierCalls).toBe(1);

    // 点击重试按钮后清除失败态并成功补页。
    fireEvent.click(screen.getByRole("button", { name: /加载更早消息失败/ }));
    await waitFor(() => expect(screen.getByText("更早一页消息")).toBeTruthy());
    expect(earlierCalls).toBe(2);
    expect(useMesh.getState().timelines.s1?.loadEarlierFailed).toBe(false);
  });

  it("P2-13：失败轮次点击重试/继续上轮在途禁用防双击重发，结束后恢复可点", async () => {
    const sendGate = deferred<boolean>();
    const sendSpy = vi.spyOn(actions, "send").mockImplementation(() => sendGate.promise);

    const errTurn: TurnEntry = {
      kind: "turn",
      key: "turn-err-1",
      ts: 1000,
      parts: [],
      state: "error",
      error: { code: "unknown", detail: "网络异常" },
      finishedAt: 2000,
      durationMs: 1000,
      waitMs: 0,
      provider: "claude",
      model: "sonnet",
      usage: null,
      retry: { text: "重发原文", images: [] },
      compactFrom: null,
      genMs: 0,
      genEstTokens: 0,
      lastStreamAt: null,
      streamSamples: [],
    };

    useMesh.setState({ connection: testConnectedState("hub-a", "Hub A") });
    render(<TurnFooter sessionId="s1" turn={errTurn} isLast />);
    const btn = screen.getByRole("button", { name: "重试" }) as HTMLButtonElement;
    fireEvent.click(btn);
    fireEvent.click(btn);
    expect(sendSpy).toHaveBeenCalledTimes(1);
    expect(btn.disabled).toBe(true);

    sendGate.resolve(false);
    await waitFor(() => expect(btn.disabled).toBe(false));
  });
});
