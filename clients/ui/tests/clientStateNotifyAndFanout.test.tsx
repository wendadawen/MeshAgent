// 多子会话并发扇出限流、前台会话通知同步与队列/归档/草稿/更新竞态边界回归测试。

import { act, cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubConnectionState, UpdateState } from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import { RPC_FANOUT_CONCURRENCY } from "../src/lib/utils";
import type { EventEnvelope, Reply } from "../src/protocol";
import { cancelQueued, openNewChat, selectSession } from "../src/state/actions";
import { createAlertBatcher } from "../src/state/alertBatch";
import { connectHub, startConnection } from "../src/state/connection";
import { errorText, fail } from "../src/state/errors";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { announceAlerts, bindActiveSessionSync, bindNotifyToastCleanup } from "../src/state/notify";
import { usePrefs } from "../src/state/prefs";
import { ingest, useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import { setDraft } from "../src/state/ui";
import { checkForUpdates, initUpdater, useUpdater } from "../src/state/updater";
import * as workspace from "../src/state/workspace";
import * as workspaceEvents from "../src/state/workspaceEvents";
import { buildArchivePlan } from "../src/views/sidebar/archiveConfirm";
import { TasksTab } from "../src/views/workspace/TasksTab";
import {
  createTestBridge,
  defaultHubReply,
  testConnectedState,
  testHub,
  testLink,
} from "./fixtures/bridge";
import {
  deferred,
  resetMeshState,
  testEnvelope,
  testQuestionEvent,
  testTask,
} from "./fixtures/domain";
import { bootMockBridge, stubMatchMedia } from "./fixtures/stubs";

describe("多子会话并发扇出限流与增量刷新回归", () => {
  const makeTask = (id: string, name: string) => testTask({ id, name, pid: 2000 });
  let stopBoot: (() => void) | null = null;
  let parent: Session;
  let children: Session[];

  beforeEach(async () => {
    const boot = await bootMockBridge({ mesh: { panels: {}, mode: "chat", toasts: [] } });
    stopBoot = boot.stop;
    parent = boot.sessions[0]!;
    children = Array.from({ length: 40 }, (_, i) =>
      makeSession({
        id: `child-${i}`,
        title: `子会话 ${i}`,
        provider: "codex",
        model: "gpt-5",
        parent_id: parent.id,
      }),
    );
    useMesh.setState((s) => ({ sessions: [parent, ...children, ...s.sessions.slice(1)] }));
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("TasksTab 面对 40 个子会话时严格限并发，且 bg_tasks_changed 仅增量刷新变化的那 1 个会话", async () => {
    let active = 0;
    let maxActive = 0;
    let wsListener: ((env: EventEnvelope) => void) | null = null;
    vi.spyOn(workspaceEvents, "onWorkspaceEvent").mockImplementation((fn) => {
      wsListener = fn;
      return () => {
        if (wsListener === fn) wsListener = null;
      };
    });

    const spy = vi.spyOn(workspace, "listBgTasks").mockImplementation(async (sid) => {
      active += 1;
      maxActive = Math.max(maxActive, active);
      await Promise.resolve();
      await Promise.resolve();
      active -= 1;
      if (sid === "child-5") return [makeTask("bg-5", "初始子任务")];
      return [];
    });

    const view = render(<TasksTab session={parent} />);
    await view.findByText("初始子任务");
    expect(spy).toHaveBeenCalledTimes(41);
    expect(maxActive).toBeLessThanOrEqual(RPC_FANOUT_CONCURRENCY);

    spy.mockClear();
    spy.mockResolvedValueOnce([makeTask("bg-5-next", "增量更新后的任务")]);
    act(() => {
      wsListener?.({
        seq: 0,
        ts: 1,
        session_id: "child-5",
        event: { type: "bg_tasks_changed" },
      });
    });
    await view.findByText("增量更新后的任务");
    expect(spy).toHaveBeenCalledTimes(1);
    expect(spy).toHaveBeenCalledWith("child-5");
  });

  it("批量失败只在原处报一条，且 rate_limited 不再误报为会话正在生成", async () => {
    expect(errorText(fail("rate_limited", "在途并发请求过多，请稍后重试"))).toBe(
      "请求过于频繁，请稍后重试",
    );
    vi.spyOn(workspace, "listBgTasks").mockRejectedValue(
      fail("rate_limited", "在途并发请求过多，请稍后重试"),
    );

    const view = render(<TasksTab session={parent} />);
    const alert = await view.findByRole("alert");
    expect(alert.textContent).toContain("请求过于频繁，请稍后重试");
    expect(view.getAllByRole("alert")).toHaveLength(1);
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("buildArchivePlan 核查 40 个子会话后台任务时同样受有界并发约束", async () => {
    let active = 0;
    let maxActive = 0;
    const spy = vi.spyOn(workspace, "listBgTasks").mockImplementation(async (sid) => {
      active += 1;
      maxActive = Math.max(maxActive, active);
      await Promise.resolve();
      active -= 1;
      return sid === "child-12" ? [makeTask("bg-12", "归档前活跃任务")] : [];
    });

    const plan = await buildArchivePlan([parent], parent.title);
    expect(spy).toHaveBeenCalledTimes(41);
    expect(maxActive).toBeLessThanOrEqual(RPC_FANOUT_CONCURRENCY);
    expect(plan?.reasons).toContain("1 个运行中的后台命令");
  });
});

describe("bindActiveSessionSync", () => {
  const origHidden = Object.getOwnPropertyDescriptor(document, "hidden");
  const origHasFocus = Object.getOwnPropertyDescriptor(document, "hasFocus");

  function setDocumentHidden(hidden: boolean) {
    Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
    document.dispatchEvent(new Event("visibilitychange"));
  }

  afterEach(() => {
    if (origHidden) Object.defineProperty(document, "hidden", origHidden);
    else Reflect.deleteProperty(document, "hidden");
    if (origHasFocus) Object.defineProperty(document, "hasFocus", origHasFocus);
    else Reflect.deleteProperty(document, "hasFocus");
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    useMesh.setState({
      toasts: [],
      hubId: null,
      activeId: null,
      mode: "chat",
      narrowView: "list",
    });
  });

  it("桌面端或不支持原生后台通知时不触发同步", () => {
    const syncActiveSession = vi.fn().mockResolvedValue(undefined);
    const { bridge } = createTestBridge({
      capabilities: {
        platform: "macos",
        canNativeNotify: true,
        nativeBackgroundNotify: false,
      },
      syncActiveSession,
    });
    useMesh.setState({ hubId: "hub-1", activeId: "s-1", mode: "chat", narrowView: "chat" });
    const off = bindActiveSessionSync(bridge);
    off();
    expect(syncActiveSession).not.toHaveBeenCalled();
  });

  it("移动端在切会话、切非聊天页、切后台与卸载时准确同步前台会话", () => {
    stubMatchMedia(true);
    setDocumentHidden(false);
    const calls: Array<{ hubId: string; sessionId: string } | null> = [];
    const syncActiveSession = vi.fn((target: { hubId: string; sessionId: string } | null) => {
      calls.push(target);
      return Promise.resolve();
    });
    const { bridge } = createTestBridge({
      capabilities: {
        platform: "android",
        canNativeNotify: true,
        nativeBackgroundNotify: true,
        canManageBatteryOptimization: true,
        canScanQr: true,
        hasHardwareKeyboard: false,
      },
      syncActiveSession,
    });

    useMesh.setState({ hubId: "hub-1", activeId: "s-1", mode: "chat", narrowView: "list" });
    const off = bindActiveSessionSync(bridge);
    expect(calls).toEqual([null]);

    useMesh.setState({ narrowView: "chat" });
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-1" });

    const countBefore = calls.length;
    useMesh.setState({ hubId: "hub-1", activeId: "s-1", mode: "chat", narrowView: "chat" });
    expect(calls.length).toBe(countBefore);

    useMesh.setState({ activeId: "s-2" });
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-2" });

    setDocumentHidden(true);
    expect(calls.at(-1)).toBeNull();
    setDocumentHidden(false);
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-2" });

    useMesh.setState({ mode: "settings" });
    expect(calls.at(-1)).toBeNull();

    useMesh.setState({ mode: "chat" });
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-2" });
    window.dispatchEvent(new Event("pagehide"));
    expect(calls.at(-1)).toBeNull();
    window.dispatchEvent(new Event("pageshow"));
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-2" });

    off();
    expect(calls.at(-1)).toBeNull();
  });

  it("前台聚焦不弹应用内通知浮窗，bindNotifyToastCleanup 响应窄屏媒体查询变化撤回系统通知", () => {
    let narrowMatches = true;
    const mediaListeners = new Set<() => void>();
    vi.stubGlobal(
      "matchMedia",
      vi.fn().mockImplementation((query: string) => ({
        get matches() {
          return narrowMatches;
        },
        media: query,
        onchange: null,
        addListener: vi.fn(),
        removeListener: vi.fn(),
        addEventListener: vi.fn((_ev: string, fn: () => void) => mediaListeners.add(fn)),
        removeEventListener: vi.fn((_ev: string, fn: () => void) => mediaListeners.delete(fn)),
        dispatchEvent: vi.fn(),
      })),
    );
    setDocumentHidden(false);
    Object.defineProperty(document, "hasFocus", { configurable: true, value: () => true });
    useMesh.setState({
      toasts: [],
      hubId: "hub-1",
      activeId: "s-1",
      mode: "chat",
      narrowView: "list",
    });

    const { bridge } = createTestBridge({
      capabilities: {
        platform: "android",
        canNativeNotify: true,
        nativeBackgroundNotify: true,
      },
    });
    const notifySpy = vi.spyOn(bridge, "notify");
    announceAlerts(bridge, [
      {
        title: "后台会话",
        kind: "approval",
        error: null,
        away: true,
        target: { hubId: "hub-1", sessionId: "s-2", kind: "approval", requestId: "ap-1" },
      },
    ]);
    expect(notifySpy).not.toHaveBeenCalled();
    expect(useMesh.getState().toasts).toHaveLength(0);

    const dismissNativeSpy = vi.fn(async () => undefined);
    const offCleanup = bindNotifyToastCleanup({
      ...bridge,
      dismissSessionNotifications: dismissNativeSpy,
    });
    expect(dismissNativeSpy).not.toHaveBeenCalled();
    narrowMatches = false;
    for (const fn of mediaListeners) fn();
    expect(dismissNativeSpy).toHaveBeenCalledWith("hub-1", "s-1");
    offCleanup();
  });
});

describe("client 队列、归档、草稿与更新边界回归", () => {
  const HUB_A = testHub("hub-a", "Hub A", { lanUrls: ["ws://127.0.0.1:4132/ws"] });
  const HUB_B = testHub("hub-b", "Hub B", { lanUrls: ["ws://192.168.1.9:4132/ws"] });
  const env = testEnvelope;
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    resetNotificationTarget();
    usePrefs.setState({ lastHubId: null, lastByHub: {} });
    resetMeshState();
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    resetNotificationTarget();
    vi.restoreAllMocks();
  });

  it("不存在的排队消息撤回时报错", async () => {
    const mockBridge = createMockBridge();
    await mockBridge.pairHub("ma1-mock-first");
    await mockBridge.connect(MOCK_HUB_ID);
    await expect(
      mockBridge.invoke(MOCK_HUB_ID, {
        type: "cancel_queued_message",
        session_id: "s-agy",
        queue_id: "missing-q",
      }),
    ).rejects.toMatchObject({ code: "not_found" });
  });

  it("并发撤回只发送一次，归档清队列，切 Hub 不保留失效草稿", async () => {
    const s1 = makeSession({ id: "s1", title: "队列会话", provider: "codex", model: "gpt-5" });
    const cancelD = deferred<Reply>();
    let cancelN = 0;
    const states = new Map<string, HubConnectionState>();
    const { bridge, emit } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      listHubs: async () => [HUB_A, HUB_B],
      connect: async (hubId) => {
        const entry = hubId === HUB_B.hubId ? HUB_B : HUB_A;
        const st = testConnectedState(entry.hubId, entry.name, {
          link: testLink("l1", "Mac", { last_seen_at: 2 }),
          latestSeq: 10,
          latencyMs: 2,
        });
        states.set(hubId, st);
        emit({ kind: "state_changed", hubId, connection: st });
      },
      getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
      invoke: async (hubId, cmd): Promise<Reply> => {
        if (cmd.type === "cancel_queued_message") return ((cancelN += 1), cancelD.promise);
        return defaultHubReply(cmd, {
          name: hubId,
          sessions: hubId === HUB_A.hubId ? [s1] : [],
          providers: PROVIDERS,
        });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const c1 = cancelQueued("s1", "q1");
    expect(await cancelQueued("s1", "q1")).toBeNull();
    expect(cancelN).toBe(1);
    const queuedMsg = { id: "q1", text: "待发", images: [] };
    cancelD.resolve({ type: "queued_message", message: queuedMsg });
    expect(await c1).toEqual(queuedMsg);

    useMesh.setState({ queues: { s1: [{ id: "q1", text: "待发", images: [] }] } });
    ingest([env(5, "s1", { type: "session_updated", session: { ...s1, archived: true } })]);
    expect(useMesh.getState().queues.s1 ?? []).toEqual([]);

    // 换个项目点新建：只有一份草稿，写好的内容跟着换到新目录，切 Hub 后仍在原 Hub 名下。
    openNewChat({ dir: "/repo-1", noDir: false });
    const { key } = useMesh.getState().newChat!;
    setDraft(key, { text: "写了一半", images: [] });
    selectSession("s1");
    openNewChat({ dir: "/repo-2", noDir: false });
    expect(useMesh.getState().newChat?.dir).toBe("/repo-2");
    expect(useMesh.getState().drafts[key]?.text).toBe("写了一半");
    await connectHub("hub-b");
    expect(useMesh.getState().drafts[key]).toBeUndefined();
    expect(useMesh.getState().hubDrafts["hub-a"]?.[key]?.text).toBe("写了一半");
  });

  it("补齐期间已归档的会话不再发出待决提醒", () => {
    const batcher = createAlertBatcher();
    batcher.onConnected("hub-a", 10, true);
    const out = batcher.processBatch(
      "hub-a",
      [
        env(6, "s1", testQuestionEvent("q-def", "s1", { deferred: true })),
        env(10, "s1", {
          type: "session_updated",
          session: makeSession({
            id: "s1",
            title: "队列会话",
            provider: "codex",
            model: "gpt-5",
            archived: true,
          }),
        }),
      ],
      [
        {
          title: "队列会话",
          kind: "question",
          error: null,
          away: true,
          target: { hubId: "hub-a", sessionId: "s1", kind: "question", requestId: "q-def" },
        },
      ],
    );
    expect(out).toEqual([]);
  });

  it("手动检查到更新后，静默检查的迟到错误不能覆盖结果", async () => {
    const silentCheck = deferred<UpdateState>();
    let checkN = 0;
    const { bridge: updBridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: async () => ({ mode: "direct", customUrl: "", autoCheck: true }),
      checkUpdate: async () =>
        (checkN += 1) === 1
          ? silentCheck.promise
          : { status: "available", current: "0.6.5", version: "0.7.0", notes: "new" },
    });
    const pInit = initUpdater(updBridge);
    await waitFor(() => expect(checkN).toBe(1));
    await checkForUpdates();
    expect(useUpdater.getState().state.status).toBe("available");
    silentCheck.resolve({ status: "error", current: "0.6.5", message: "timeout" });
    await pInit;
    expect(useUpdater.getState().state.status).toBe("available");
  });
});
