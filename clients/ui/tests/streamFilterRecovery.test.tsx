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
      title: "开源模型太极模板",
      provider: "agy",
      model: "gemini-neon",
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
          return { type: "ok" };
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
              text: "--prefix-match-unit 512这个参数是做什么的?",
              images: [],
            }),
            env(11, "s1", { type: "turn_started", turn_id: "t2", kind: "chat" }),
            env(12, "s1", {
              type: "text_delta",
              text: "该参数用于控制前缀匹配的最小块对齐粒度。",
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
            text: "--prefix-match-unit 512这个参数是做什么的?",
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
    expect(screen.queryByText("--prefix-match-unit 512这个参数是做什么的?")).toBeNull();

    // 3. Hub 确认 SetFocus 后，立即放行 get_session 拉回完整正文并渲染复制按钮与完整回答。
    await act(async () => {
      focusGate.resolve({ type: "ok" });
      await Promise.resolve();
    });

    await screen.findByText("该参数用于控制前缀匹配的最小块对齐粒度。");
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
        return { type: "ok" };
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

  it("ensureLoaded 在加载中途切离会话触发过滤事件时将 buffer 标旧，绝不提交残缺时间线", async () => {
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

    // 初次带过滤残缺缓冲的结果被丢弃并自动重试，最终拿到完整正文。
    expect(getCount).toBe(2);
    const entries = useMesh.getState().timelines.s1?.entries ?? [];
    const turn = entries.find((e) => e.kind === "turn");
    expect(turn?.kind === "turn" && turn.parts.some((p) => p.kind === "text")).toBe(true);
  });
});
