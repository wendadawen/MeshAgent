// 移动端/跨会话 StreamFilter 切流竞态与防空壳回合专项回归测试。

import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Command, Event, Reply } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { bindHubFocusSync } from "../src/state/focusSync";
import { ensureLoaded } from "../src/state/sessionLoad";
import { ingest, loadingBuffers, useMesh } from "../src/state/store";
import { clearWatchedStreamSession, isSessionStreamWatched } from "../src/state/streamWatch";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { ChatView } from "../src/views/chat/ChatView";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import {
  deferred,
  resetMeshState,
  testDetail,
  testEnvelope,
  testTurnFinished,
} from "./fixtures/domain";

const HUB_M = testHub("hub-m", "Mobile Hub");
const origHidden = Object.getOwnPropertyDescriptor(document, "hidden");
const origMatchMedia = window.matchMedia;
let stopConn: (() => void) | null = null;

function setHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
}

function setNarrow(matches: boolean) {
  window.matchMedia = vi.fn().mockImplementation((query: string) => ({
    matches,
    media: query,
    onchange: null,
    addListener: vi.fn(),
    removeListener: vi.fn(),
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    dispatchEvent: vi.fn(),
  }));
}

const env = (seq: number, sid: string, event: Event) => testEnvelope(seq, sid, event, seq * 1000);

afterEach(() => {
  stopConn?.();
  stopConn = null;
  clearWatchedStreamSession();
  cleanup();
  if (origHidden) Object.defineProperty(document, "hidden", origHidden);
  else Reflect.deleteProperty(document, "hidden");
  window.matchMedia = origMatchMedia;
  loadingBuffers.clear();
  resetMeshState();
  vi.restoreAllMocks();
});

describe("StreamFilter 防空壳回合与 SetFocus 确认屏障", () => {
  it("移动端锁屏后台期 Hub 跳过正文后，解锁切回时绝不折叠无正文空壳回合，而是等 SetFocus 确认后完整补拉", async () => {
    setNarrow(true);
    setHidden(false);
    const s1 = makeSession({
      id: "s1",
      title: "移动端同步会话",
      provider: "agy",
      model: "gemini-2.5-pro",
      status: "idle",
    });
    const focusGate = deferred<Reply>();
    let gateNextFocus = false;
    let getSessionCalls = 0;
    const order: string[] = [];

    const { bridge, emit } = createTestBridge({
      capabilities: {
        platform: "android",
        canNativeNotify: true,
        nativeBackgroundNotify: true,
        hasHardwareKeyboard: false,
      },
      listHubs: async () => [HUB_M],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: HUB_M.hubId,
          connection: { ...testConnectedState(HUB_M.hubId, HUB_M.name), connGen: 1 },
        });
      },
      getHubState: async () => ({ ...testConnectedState(HUB_M.hubId, HUB_M.name), connGen: 1 }),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "set_focus") {
          order.push(`set_focus:${cmd.stream.mode}`);
          if (gateNextFocus && cmd.stream.mode === "session") {
            gateNextFocus = false;
            return focusGate.promise;
          }
          return { type: "focused", seq: 0 };
        }
        if (cmd.type === "get_session" && cmd.session_id === "s1") {
          getSessionCalls += 1;
          order.push(`get_session:${getSessionCalls}`);
          if (getSessionCalls === 1) {
            return testDetail(s1, [
              env(1, "s1", { type: "user_message", text: "旧问题", images: [] }),
              env(2, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
              env(3, "s1", { type: "text_delta", text: "旧回答正文" }),
              env(4, "s1", testTurnFinished("t1", true, { duration_ms: 1000 })),
            ]);
          }
          return testDetail(s1, [
            env(1, "s1", { type: "user_message", text: "旧问题", images: [] }),
            env(2, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
            env(3, "s1", { type: "text_delta", text: "旧回答正文" }),
            env(4, "s1", testTurnFinished("t1", true, { duration_ms: 1000 })),
            env(10, "s1", {
              type: "user_message",
              text: "请帮我总结这次同步改动的核心要点",
              images: [],
            }),
            env(11, "s1", { type: "turn_started", turn_id: "t2", kind: "chat" }),
            env(12, "s1", {
              type: "text_delta",
              text: "本次同步主要完成了状态恢复与防重复拉取优化。",
            }),
            env(13, "s1", testTurnFinished("t2", true, { duration_ms: 25_000 })),
          ]);
        }
        return defaultHubReply(cmd, { name: HUB_M.name, sessions: [s1], providers: PROVIDERS });
      },
    });

    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));
    act(() => {
      useMesh.setState({ activeId: "s1", narrowView: "chat", mode: "chat" });
    });

    render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    await screen.findByText("旧回答正文");
    expect(isSessionStreamWatched("s1")).toBe(true);
    order.length = 0;

    // 1. 移动端锁屏/退后台 -> 上报 StreamFilter::None。
    act(() => {
      setHidden(true);
      document.dispatchEvent(new Event("visibilitychange"));
    });
    expect(isSessionStreamWatched("s1")).toBe(false);

    // 2. 解锁回前台：触发 set_focus(session=s1)，但网络尚未返回。
    // 此时 Android WebView 解冻并冲出后台期被 Hub 过滤掉 text_delta 的残缺批次 [user_message, turn_started, turn_finished]。
    gateNextFocus = true;
    act(() => {
      setHidden(false);
      document.dispatchEvent(new Event("visibilitychange"));
    });
    expect(isSessionStreamWatched("s1")).toBe(false);
    // get_session 必须等待 set_focus 确认，绝不能在过滤解除前发出。
    expect(getSessionCalls).toBe(1);

    act(() => {
      emit({
        kind: "envelope_batch",
        hubId: HUB_M.hubId,
        envelopes: [
          env(10, "s1", {
            type: "user_message",
            text: "请帮我总结这次同步改动的核心要点",
            images: [],
          }),
          env(11, "s1", { type: "turn_started", turn_id: "t2", kind: "chat" }),
          env(13, "s1", testTurnFinished("t2", true, { duration_ms: 25_000 })),
        ],
      });
    });

    // 残缺批次绝不能被折叠出空壳回合，且旧对话仍保留在屏幕上零白屏。
    expect(useMesh.getState().timelines.s1?.loaded).toBe(false);
    expect(screen.getByText("旧回答正文")).toBeTruthy();
    expect(screen.queryByText("请帮我总结这次同步改动的核心要点")).toBeNull();

    // 3. Hub 确认 SetFocus 后，立即放行 get_session 拉回完整正文并渲染复制按钮与完整回答。
    await act(async () => {
      focusGate.resolve({ type: "focused", seq: 13 });
      await Promise.resolve();
    });

    await screen.findByText("本次同步主要完成了状态恢复与防重复拉取优化。");
    expect(getSessionCalls).toBe(2);
    expect(isSessionStreamWatched("s1")).toBe(true);
    expect(useMesh.getState().timelines.s1?.loaded).toBe(true);
    expect(order).toEqual(["set_focus:none", "set_focus:session", "get_session:2"]);
  });

  it("移动端仅查看当前会话工作区面板（narrowView=panel）不暂停正文流；pagehide 后经 visibilitychange 恢复能解除隐藏态", async () => {
    setNarrow(true);
    setHidden(false);
    const s1 = makeSession({
      id: "s1",
      title: "活跃会话",
      provider: "codex",
      model: "gpt-5",
      status: "running",
    });
    const focusCmds: Command[] = [];
    const { bridge } = createTestBridge({
      capabilities: {
        platform: "android",
        canNativeNotify: true,
        nativeBackgroundNotify: true,
        hasHardwareKeyboard: false,
      },
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "set_focus") focusCmds.push(cmd);
        return { type: "focused", seq: 3 };
      },
    });

    useMesh.setState({
      hubId: "hub-m",
      activeId: "s1",
      mode: "chat",
      narrowView: "chat",
      sessions: [s1],
      timelines: {
        s1: {
          ...foldEvents(
            [env(1, "s1", { type: "user_message", text: "hi", images: [] })],
            EMPTY_TIMELINE,
          ),
          loaded: true,
        },
      },
      connection: { ...testConnectedState("hub-m", "Hub M"), connGen: 1 },
    });

    const unbind = bindHubFocusSync(bridge);
    try {
      expect(focusCmds.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: "s1",
        stream: { mode: "session", session_id: "s1" },
      });

      // 切到右侧工作区面板（文件/Git/网页）时 session_id 置 null（允许通知），但正文流仍订阅 s1，不触发标旧停流。
      act(() => {
        useMesh.setState({ narrowView: "panel" });
      });
      expect(focusCmds.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: null,
        stream: { mode: "session", session_id: "s1" },
      });
      expect(isSessionStreamWatched("s1")).toBe(true);
      expect(useMesh.getState().timelines.s1?.loaded).toBe(true);

      // Android 触发 pagehide 后仅收到 visibilitychange(!hidden)（无 pageshow）也必须正常恢复订阅。
      act(() => {
        useMesh.setState({ narrowView: "chat" });
        window.dispatchEvent(new Event("pagehide"));
      });
      expect(focusCmds.at(-1)).toMatchObject({
        type: "set_focus",
        active: false,
        stream: { mode: "none" },
      });
      expect(isSessionStreamWatched("s1")).toBe(false);

      // 未确认期间收到缺失正文的 turn_finished 时立刻清空待折叠缓冲并标旧；即使仅收到半截 turn_started，回前台也会标旧重拉。
      act(() => {
        ingest([
          env(2, "s1", { type: "turn_started", turn_id: "t-bg", kind: "chat" }),
          env(3, "s1", testTurnFinished("t-bg", true, { duration_ms: 800 })),
        ]);
      });
      expect(useMesh.getState().timelines.s1?.loaded).toBe(false);

      await act(async () => {
        setHidden(false);
        document.dispatchEvent(new Event("visibilitychange"));
        await Promise.resolve();
      });
      expect(focusCmds.at(-1)).toMatchObject({
        type: "set_focus",
        active: true,
        session_id: "s1",
        stream: { mode: "session", session_id: "s1" },
      });
      expect(isSessionStreamWatched("s1")).toBe(true);
    } finally {
      unbind();
    }
  });

  it("ensureLoaded 在加载中途切离会话触发过滤事件时先显示已有内容，回到前台后补齐正文", async () => {
    setNarrow(true);
    setHidden(false);
    const s1 = makeSession({
      id: "s1",
      title: "加载中断测试",
      provider: "codex",
      model: "gpt-5",
      status: "running",
    });
    const firstGet = deferred<Reply>();
    let getCount = 0;

    const { bridge, emit } = createTestBridge({
      capabilities: {
        platform: "android",
        canNativeNotify: true,
        nativeBackgroundNotify: true,
        hasHardwareKeyboard: false,
      },
      listHubs: async () => [HUB_M],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: HUB_M.hubId,
          connection: { ...testConnectedState(HUB_M.hubId, HUB_M.name), connGen: 1 },
        });
      },
      getHubState: async () => ({ ...testConnectedState(HUB_M.hubId, HUB_M.name), connGen: 1 }),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "get_session" && cmd.session_id === "s1") {
          getCount += 1;
          if (getCount === 1) return firstGet.promise;
          return testDetail(s1, [
            env(1, "s1", { type: "user_message", text: "完整问题", images: [] }),
            env(2, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
            env(3, "s1", { type: "text_delta", text: "重试后拉回完整正文" }),
            env(4, "s1", testTurnFinished("t1", true, { duration_ms: 500 })),
          ]);
        }
        return defaultHubReply(cmd, { name: HUB_M.name, sessions: [s1], providers: PROVIDERS });
      },
    });

    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));
    act(() => {
      useMesh.setState({ activeId: "s1", narrowView: "chat", mode: "chat" });
    });

    const loadTask = ensureLoaded("s1");
    await waitFor(() => expect(getCount).toBe(1));

    // 加载中途切到后台（StreamFilter::None），随后加载期缓冲收到缺失正文的 turn_finished。
    act(() => {
      setHidden(true);
      document.dispatchEvent(new Event("visibilitychange"));
      ingest([env(4, "s1", testTurnFinished("t1", true, { duration_ms: 500 }))]);
    });

    await act(async () => {
      firstGet.resolve(
        testDetail(s1, [
          env(1, "s1", { type: "user_message", text: "完整问题", images: [] }),
          env(2, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
        ]),
      );
      await loadTask;
    });

    // 后台拿到的那一份缺正文：不当作完整内容，也不反复重试；回到前台后补齐。
    expect(getCount).toBe(1);
    expect(useMesh.getState().timelines.s1?.loaded).toBe(false);
    render(<ChatView narrow collapsed={false} onExpand={() => {}} />);
    await act(async () => {
      setHidden(false);
      document.dispatchEvent(new Event("visibilitychange"));
    });
    expect(await screen.findByText("重试后拉回完整正文")).toBeTruthy();
  });

  it("子会话冷启动直入与热切链均等待 SetFocus 确认后再拉历史，确认后实时接收用户提问与正文流", async () => {
    setNarrow(false);
    setHidden(false);
    const parent = makeSession({
      id: "p1",
      title: "父会话",
      provider: "codex",
      model: "gpt-5",
      status: "idle",
    });
    const child = makeSession({
      id: "c1",
      parent_id: "p1",
      title: "子代理",
      provider: "codex",
      model: "gpt-5",
      status: "idle",
    });
    const focusGates: Array<ReturnType<typeof deferred<Reply>>> = [];
    const order: string[] = [];
    let getCount = 0;

    const { bridge, emit } = createTestBridge({
      capabilities: {
        platform: "macos",
        canNativeNotify: true,
        nativeBackgroundNotify: false,
        hasHardwareKeyboard: true,
      },
      listHubs: async () => [HUB_M],
      connect: async () => {
        emit({
          kind: "state_changed",
          hubId: HUB_M.hubId,
          connection: { ...testConnectedState(HUB_M.hubId, HUB_M.name), connGen: 1 },
        });
      },
      getHubState: async () => ({ ...testConnectedState(HUB_M.hubId, HUB_M.name), connGen: 1 }),
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (
          cmd.type === "set_focus" &&
          cmd.stream.mode === "session" &&
          cmd.stream.session_id === "c1"
        ) {
          order.push(`set_focus:c1:${focusGates.length + 1}`);
          const gate = deferred<Reply>();
          focusGates.push(gate);
          return gate.promise;
        }
        if (cmd.type === "get_session" && cmd.session_id === "c1") {
          getCount += 1;
          order.push(`get_session:c1:${getCount}`);
          return testDetail(child, [
            env(1, "c1", { type: "user_message", text: "首轮委派任务", images: [] }),
            env(2, "c1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
            env(3, "c1", { type: "text_delta", text: "首轮委派结果" }),
            env(4, "c1", testTurnFinished("t1", true, { duration_ms: 800 })),
          ]);
        }
        return defaultHubReply(cmd, {
          name: HUB_M.name,
          sessions: [parent, child],
          providers: PROVIDERS,
        });
      },
    });

    // 冷启动直接停在子会话 c1：新连接在 SetFocus(Session(c1)) 确认前绝不放行 get_session，也绝不视作已订阅。
    useMesh.setState({ activeId: "c1", mode: "chat", narrowView: "chat" });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(focusGates).toHaveLength(1));
    expect(isSessionStreamWatched("c1")).toBe(false);
    expect(getCount).toBe(0);

    const view = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    expect(getCount).toBe(0);

    await act(async () => {
      focusGates[0]!.resolve({ type: "focused", seq: 4 });
      await Promise.resolve();
    });
    await screen.findByText("首轮委派结果");
    expect(isSessionStreamWatched("c1")).toBe(true);
    expect(order).toEqual(["set_focus:c1:1", "get_session:c1:1"]);

    // 确认后用户在子会话直接提问：UserMessage 与流式正文实时到达并直接渲染，无需退出重进。
    act(() => {
      emit({
        kind: "envelope_batch",
        hubId: HUB_M.hubId,
        envelopes: [
          env(10, "c1", { type: "user_message", text: "为什么提前停了？", images: [] }),
          env(11, "c1", { type: "turn_started", turn_id: "t2", kind: "chat" }),
          env(12, "c1", { type: "text_delta", text: "因为结论已经充分，主动释放了算力。" }),
          env(13, "c1", testTurnFinished("t2", true, { duration_ms: 16_000 })),
        ],
      });
    });
    expect(view.getByText("为什么提前停了？")).toBeTruthy();
    expect(view.getByText("因为结论已经充分，主动释放了算力。")).toBeTruthy();

    // 同 Hub 热切链（connGen 1 -> 2）到新连接时，子会话必须重新等待新连接确认 SetFocus 并标旧补齐。
    act(() => {
      emit({
        kind: "state_changed",
        hubId: HUB_M.hubId,
        connection: {
          ...testConnectedState(HUB_M.hubId, HUB_M.name, { latestSeq: 13 }),
          connGen: 2,
        },
      });
    });
    await waitFor(() => expect(focusGates).toHaveLength(2));
    expect(isSessionStreamWatched("c1")).toBe(false);
    // 切链空档里开始的一轮缺用户提问与正文，只能靠确认后重拉。
    act(() => {
      emit({
        kind: "envelope_batch",
        hubId: HUB_M.hubId,
        envelopes: [env(16, "c1", { type: "turn_started", turn_id: "t3", kind: "chat" })],
      });
    });
    expect(useMesh.getState().timelines.c1?.loaded).toBe(false);
    expect(getCount).toBe(1);

    await act(async () => {
      focusGates[1]!.resolve({ type: "focused", seq: 16 });
      await Promise.resolve();
    });
    await waitFor(() => expect(getCount).toBe(2));
    expect(isSessionStreamWatched("c1")).toBe(true);
  });
});
