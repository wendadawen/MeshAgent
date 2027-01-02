// 通知点击定位、跨主机切换、冷启动/去重、安全退化与纯导航不变量回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { DesktopBrowserBridge, HubEntry, NotifyTarget } from "../src/bridge/interface";
import { createElectronBridge } from "../src/bridge/electron";
import { createTauriBridge } from "../src/bridge/tauri";
import type { Event as MeshEvent, EventEnvelope, Reply, Session } from "../src/protocol";
import { openNewChat, selectSession, send } from "../src/state/actions";
import { removeHub, startConnection } from "../src/state/connection";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { useMesh } from "../src/state/store";
import { openSettings } from "../src/state/ui";
import { ChatView } from "../src/views/chat/ChatView";
import { testConnectedState, testHub } from "./fixtures/bridge";
import {
  deferred,
  resetMeshState,
  testApprovalEvent,
  testDetail,
  testEnvelope,
  testQuestionEvent,
  testSession as mkDomainSession,
  testTurnFinished,
  type Deferred,
} from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";

const tauriInvokeMock = vi.fn();
const tauriListenMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => tauriInvokeMock(...args),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: (...args: unknown[]) => tauriListenMock(...args),
}));

const envelopes = (sessionId: string, events: MeshEvent[]): EventEnvelope[] =>
  events.map((event, i) => testEnvelope(i + 1, sessionId, event));
const turnFin = (turn_id: string, ok = true): MeshEvent =>
  testTurnFinished(turn_id, ok, { duration_ms: 80 });
const approvalEv = (id: string, session_id: string, summary = "echo"): MeshEvent =>
  testApprovalEvent(id, session_id, { summary });

const BASE_TS = 1_700_000_000_000;
const SESSION_BASE = { provider: "agy", model: "gemini-2.5-pro" } as const;
const testSession = (id: string, title: string, at: number, extra?: Partial<Session>) =>
  mkDomainSession({ id, title, ...SESSION_BASE, created_at: at - 1_000, updated_at: at, ...extra });

const makeHub = (hubId: string, name: string): HubEntry =>
  testHub(hubId, name, { lanUrls: ["ws://127.0.0.1:9000"] });

interface HubFixture {
  entry: HubEntry;
  sessions: Session[];
  eventsBySession?: Record<string, EventEnvelope[]>;
  pendingListSessions?: Deferred<Reply>;
}

const NO_MUTATION_CMDS = new Set([
  "respond_approval",
  "respond_question",
  "send_message",
  "archive_session",
]);

function createHarness(
  fixtures: HubFixture[],
  options?: {
    pendingNotification?: NotifyTarget | null;
    deferConnectFor?: Set<string>;
    deferListHubs?: Deferred<HubEntry[]>;
  },
) {
  const fixtureMap = new Map(fixtures.map((f) => [f.entry.hubId, f]));
  let restart: ((generation: number) => void) | undefined;
  let pendingOnce = options?.pendingNotification ?? null;
  const h = createMultiHubHarness({
    hubs: fixtures.map((f) => f.entry),
    capabilities: { canNativeNotify: true },
    deferConnectFor: options?.deferConnectFor,
    emitDisconnect: false,
    connectState: (hubId, entry) => testConnectedState(hubId, entry.name, { latestSeq: 10 }),
    settingsByHub: Object.fromEntries(fixtures.map((f) => [f.entry.hubId, { idle_minutes: 0 }])),
    bridge: {
      ...(options?.deferListHubs ? { listHubs: () => options.deferListHubs!.promise } : {}),
      onCoreRestart: (fn) => {
        restart = fn;
        return () => {
          restart = undefined;
        };
      },
      notify: vi.fn().mockResolvedValue(undefined),
      takePendingNotification: vi.fn(async () => {
        const next = pendingOnce;
        pendingOnce = null;
        return next;
      }),
    },
    onRemoveHub: (hubId) => {
      fixtureMap.delete(hubId);
    },
    onInvoke: (hubId, command) => {
      const fix = fixtureMap.get(hubId);
      if (!fix) throw new Error("hub_not_found");
      if (command.type === "list_sessions") {
        return fix.pendingListSessions
          ? fix.pendingListSessions.promise
          : { type: "sessions", sessions: fix.sessions.map((s) => ({ ...s })) };
      }
      if (command.type === "get_session") {
        const session = fix.sessions.find((s) => s.id === command.session_id);
        if (!session) throw new Error("not_found");
        return testDetail({ ...session }, fix.eventsBySession?.[session.id] ?? [], { collab: [] });
      }
      return undefined;
    },
  });
  const tap = (target: NotifyTarget) => act(() => h.emit({ kind: "notification_clicked", target }));
  return { ...h, tap, fixtureMap, restart: (generation: number) => restart?.(generation) };
}

function resetStore() {
  resetNotificationTarget();
  resetMeshState({ narrowView: "chat" });
}

describe("通知点击定位与跨主机导航", () => {
  let stopConn: (() => void) | null = null;
  const boot = (fixtures: HubFixture[], options?: Parameters<typeof createHarness>[1]) => {
    stopConn?.();
    resetStore();
    const h = createHarness(fixtures, options);
    stopConn = startConnection(h.bridge);
    return h;
  };
  beforeEach(() => {
    tauriInvokeMock.mockReset();
    tauriListenMock.mockReset();
    resetStore();
  });
  afterEach(() => {
    stopConn?.();
    stopConn = null;
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("Electron 桥在桌面透传 target 并兼容普通通知，Tauri 移动端 notify 为空操作且支持 takePendingNotification", async () => {
    const elInvoke = vi.fn().mockResolvedValue(null);
    const hostWin = window as Window & { __MESH_ELECTRON__?: unknown };
    hostWin.__MESH_ELECTRON__ = {
      platform: "macos",
      invoke: elInvoke,
      onBridgeEvent: () => () => undefined,
      onHostResume: () => () => undefined,
      window: {
        setBadge: () => undefined,
        isFullScreen: async () => false,
        onFullScreenChange: () => () => undefined,
      },
      browser: {} as DesktopBrowserBridge,
    };
    const target: NotifyTarget = {
      hubId: "hub-mac",
      sessionId: "s-1",
      kind: "done",
      turnId: "t-1",
    };
    try {
      const macBridge = createElectronBridge();
      await macBridge.notify("标题", "已完成");
      expect(elInvoke).toHaveBeenLastCalledWith("mesh_notify", {
        title: "标题",
        body: "已完成",
        silent: true,
      });
      await macBridge.syncNotifyPrefs({ done: true, failed: true, approval: true, sound: true });
      await macBridge.notify("标题", "已完成", target);
      expect(elInvoke).toHaveBeenLastCalledWith("mesh_notify", {
        title: "标题",
        body: "已完成",
        silent: false,
        target,
      });
      elInvoke.mockResolvedValueOnce(target);
      expect(await macBridge.takePendingNotification?.()).toEqual(target);
      expect(elInvoke).toHaveBeenLastCalledWith("mesh_take_pending_notification", undefined);
      elInvoke.mockClear();
      await macBridge.syncNotifyPrefs({ done: true, failed: true, approval: true, sound: false });
      expect(elInvoke).not.toHaveBeenCalled();
    } finally {
      delete hostWin.__MESH_ELECTRON__;
    }

    tauriInvokeMock.mockClear();
    tauriInvokeMock.mockResolvedValue(null);
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(
      "Mozilla/5.0 (Linux; Android 14; Pixel 8)",
    );
    const androidBridge = createTauriBridge();
    await androidBridge.notify("标题", "等待审批", {
      hubId: "hub-mob",
      sessionId: "s-2",
      kind: "approval",
      requestId: "ap-1",
    });
    expect(await androidBridge.localHubStatus()).toEqual({
      supported: false,
      running: false,
      pairingCode: null,
    });
    expect(tauriInvokeMock).not.toHaveBeenCalled();
    await androidBridge.syncNotifyPrefs({
      done: true,
      failed: false,
      approval: true,
      sound: false,
    });
    expect(tauriInvokeMock).toHaveBeenCalledWith("mesh_sync_notify_prefs", {
      done: true,
      failed: false,
      approval: true,
      sound: false,
    });
    await androidBridge.syncActiveSession?.({ hubId: "hub-mob", sessionId: "s-2" });
    expect(tauriInvokeMock).toHaveBeenLastCalledWith("mesh_set_active_session", {
      hubId: "hub-mob",
      sessionId: "s-2",
    });
    await androidBridge.syncActiveSession?.(null);
    expect(tauriInvokeMock).toHaveBeenLastCalledWith("mesh_set_active_session", {
      hubId: null,
      sessionId: null,
    });
    await androidBridge.takePendingNotification?.();
    expect(tauriInvokeMock).toHaveBeenCalledWith("mesh_take_pending_notification");
  });

  it("按 turnId/requestId 精准定位、退化且支持再次点开，定位不置已读也不在重连重放", async () => {
    const s1 = testSession("s1", "双轮与审批", BASE_TS + 2_000, { unread: true });
    const sDone = testSession("s-done", "已解决审批会话", BASE_TS + 1_000, { unread: true });
    const events1 = envelopes("s1", [
      { type: "user_message", text: "第一问", images: [] },
      { type: "turn_started", turn_id: "t1", kind: "chat" },
      { type: "tool_started", call_id: "c1", name: "read", input_summary: "a.ts" },
      { type: "tool_finished", call_id: "c1", ok: true, output_summary: "ok" },
      { type: "text_delta", text: "第一轮正式结论" },
      turnFin("t1", true),
      { type: "turn_started", turn_id: "t-err", kind: "chat" },
      turnFin("t-err", false),
      { type: "turn_started", turn_id: "t2", kind: "chat" },
      approvalEv("ap-old", "s1", "echo old"),
      { type: "approval_resolved", approval_id: "ap-old", decision: "allow" },
      approvalEv("ap-live", "s1", "echo live"),
      testQuestionEvent("q-live", "s1", {
        items: [
          {
            id: "qi-live",
            prompt: "选择发布渠道？",
            options: [{ id: "o1", label: "内测" }],
            multi_select: false,
            required: false,
            allow_text: true,
          },
        ],
        created_at: 3,
      }),
    ]);
    const eventsDone = envelopes("s-done", [
      { type: "turn_started", turn_id: "td1", kind: "chat" },
      approvalEv("ap-done", "s-done", "echo ok"),
      {
        type: "approval_resolved",
        approval_id: "ap-done",
        decision: "allow",
      },
      { type: "text_delta", text: "审批后最终答复" },
      turnFin("td1", true),
    ]);
    const h = boot([
      {
        entry: makeHub("hub-a", "Hub A"),
        sessions: [s1, sDone],
        eventsBySession: { s1: events1, "s-done": eventsDone },
      },
    ]);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(2));

    vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockReturnValue(5_000);
    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(400);
    const rectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        const curBox = this.closest<HTMLElement>('[class*="_scroll_"]');
        const y = (docTop: number) => docTop - (curBox?.scrollTop ?? 0);
        if (this.dataset.turnReplyStart && this.closest('[data-turn-id="t1"]'))
          return new DOMRect(0, y(320), 600, 120);
        if (this.dataset.turnError !== undefined && this.closest('[data-turn-id="t-err"]'))
          return new DOMRect(0, y(440), 600, 120);
        if (this.dataset.turnId === "t-err") return new DOMRect(0, y(440), 600, 120);
        if (this.dataset.requestId === "ap-live") return new DOMRect(0, y(580), 600, 120);
        if (this.dataset.requestId === "q-live") return new DOMRect(0, y(760), 600, 120);
        if (this.dataset.replyStart) return new DOMRect(0, y(490), 600, 120);
        return new DOMRect(0, 20, 600, 400);
      });

    const view = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    await waitFor(() => expect(useMesh.getState().timelines.s1?.loaded).toBe(true));
    let box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
    if (!box) throw new Error("缺少滚动容器");

    // 1. 定位非末轮答复开头（保留 24px 顶安全距 -> 276）、失败轮次（底落入视口下半区 -> 172）、未决提问（对齐视口 35% 处保留上下文 -> 600）。
    box.scrollTop = 0;
    const t1Target: NotifyTarget = { hubId: "hub-a", sessionId: "s1", kind: "done", turnId: "t1" };
    h.tap(t1Target);
    expect(box.scrollTop).toBe(276);
    expect(useMesh.getState().notificationTarget).toBeNull();
    box.scrollTop = 40;
    h.tap(t1Target);
    expect(box.scrollTop).toBe(276);

    box.scrollTop = 0;
    h.tap({ hubId: "hub-a", sessionId: "s1", kind: "failed", turnId: "t-err" });
    expect(box.scrollTop).toBe(172);

    box.scrollTop = 0;
    h.tap({ hubId: "hub-a", sessionId: "s1", kind: "question", requestId: "q-live" });
    expect(box.scrollTop).toBe(600);

    // 2. 已解决审批退化至其他未决卡片 ap-live（420）；无其他未决时与超分页 turnId 退化至 [data-reply-start]（approval -> 330，done -> 446）。
    box.scrollTop = 0;
    h.tap({ hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-old" });
    expect(box.scrollTop).toBe(420);

    h.tap({ hubId: "hub-a", sessionId: "s-done", kind: "approval", requestId: "ap-done" });
    await waitFor(() => expect(useMesh.getState().timelines["s-done"]?.loaded).toBe(true));
    box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
    if (!box) throw new Error("缺少 s-done 滚动容器");
    expect(box.scrollTop).toBe(330);

    box.scrollTop = 0;
    h.tap({ hubId: "hub-a", sessionId: "s-done", kind: "done", turnId: "t-older-page" });
    expect(box.scrollTop).toBe(446);

    const mutations = h.invoked.filter(({ command }) => NO_MUTATION_CMDS.has(command.type));
    expect(mutations).toHaveLength(0);

    // 点通知进入未读会话 s1 与 s-done 时各自立消未读绿点（并发 get_session 旧快照不得把绿点覆写回来），重连与后续交互不重复发已读请求。
    expect(useMesh.getState().sessions.find((s) => s.id === "s1")?.unread).toBe(false);
    expect(useMesh.getState().sessions.find((s) => s.id === "s-done")?.unread).toBe(false);
    expect(
      h.invoked
        .filter(({ command }) => command.type === "mark_session_read")
        .map(({ command }) => (command.type === "mark_session_read" ? command.session_id : "")),
    ).toEqual(["s1", "s-done"]);

    box.scrollTop = 90;
    act(() => {
      h.emit({
        kind: "state_changed",
        hubId: "hub-a",
        connection: { state: "reconnecting", attempt: 1 },
      });
      h.emit({
        kind: "state_changed",
        hubId: "hub-a",
        connection: testConnectedState("hub-a", "Hub A", { latestSeq: 20 }),
      });
    });
    expect(box.scrollTop).toBe(90);
    fireEvent.pointerDown(screen.getByText("审批后最终答复"));
    expect(h.invoked.filter(({ command }) => command.type === "mark_session_read")).toHaveLength(2);
    rectSpy.mockRestore();
  });

  it("跨 Hub 切换等待真实状态，已移除配对不打开错误主机，设置态不丢草稿且显式取消让位", async () => {
    const sA = testSession("sa1", "主机 A 会话", BASE_TS + 1_000);
    const sB1 = testSession("sb1", "主机 B 默认会话", BASE_TS + 2_000);
    const sB2 = testSession("sb2", "主机 B 目标会话", BASE_TS + 1_000, { unread: true });
    const hubBList = deferred<Reply>();
    const h = boot(
      [
        { entry: makeHub("hub-a", "Hub A"), sessions: [sA] },
        {
          entry: makeHub("hub-b", "Hub B"),
          sessions: [sB1, sB2],
          pendingListSessions: hubBList,
        },
      ],
      { deferConnectFor: new Set(["hub-b"]) },
    );
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sa1"));

    // 已移除 Hub 来源：静默忽略，不打开当前主机任何会话，也不离开设置态或丢草稿。
    useMesh.setState({
      mode: "settings",
      settingsPage: "network",
      drafts: { sa1: { text: "草稿还在", images: [] } },
    });
    h.tap({ hubId: "hub-removed", sessionId: "sa1", kind: "done", turnId: "t1" });
    expect(useMesh.getState().hubId).toBe("hub-a");
    expect(useMesh.getState().mode).toBe("settings");
    expect(useMesh.getState().drafts.sa1?.text).toBe("草稿还在");

    // 同 Hub 设置态点击有效通知：切回目标对话并保留草稿。
    h.tap({ hubId: "hub-a", sessionId: "sa1", kind: "done", turnId: "t-missing" });
    expect(useMesh.getState().mode).toBe("chat");
    expect(useMesh.getState().activeId).toBe("sa1");
    expect(useMesh.getState().drafts.sa1?.text).toBe("草稿还在");

    // 跨 Hub 等待真实 connected 与 list_sessions 就绪；在途重复点击只发起一次切换。
    const crossTarget: NotifyTarget = {
      hubId: "hub-b",
      sessionId: "sb2",
      kind: "approval",
      requestId: "ap-b",
    };
    h.tap(crossTarget);
    h.tap(crossTarget);
    await waitFor(() => expect(h.connectCalls.filter((id) => id === "hub-b")).toHaveLength(1));
    act(() => h.finishConnect("hub-b"));
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    expect(useMesh.getState().activeId).toBeNull();

    hubBList.resolve({ type: "sessions", sessions: [sB1, sB2] });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sb2"));
    expect(useMesh.getState().notificationTarget?.requestId).toBe("ap-b");

    // 用户新建、发送输入、切进设置或移除目标 Hub 均显式取消待定位目标，不抢选择也不串主机。
    act(() => openNewChat());
    expect(useMesh.getState().notificationTarget).toBeNull();

    h.tap({ hubId: "hub-b", sessionId: "sb2", kind: "done", turnId: "t-send" });
    expect(useMesh.getState().notificationTarget?.turnId).toBe("t-send");
    await send("sb2", "继续", []);
    expect(useMesh.getState().notificationTarget).toBeNull();

    const hubA2 = deferred<Reply>();
    const fixA = h.fixtureMap.get("hub-a");
    if (fixA) fixA.pendingListSessions = hubA2;
    h.tap({ hubId: "hub-a", sessionId: "sa1", kind: "done", turnId: "t-a2" });
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
    act(() => openSettings("general"));
    hubA2.resolve({ type: "sessions", sessions: [sA] });
    await waitFor(() => expect(useMesh.getState().sessions[0]?.id).toBe("sa1"));
    expect(useMesh.getState().mode).toBe("settings");
    expect(useMesh.getState().notificationTarget).toBeNull();

    const fixB = h.fixtureMap.get("hub-b");
    if (fixB) fixB.pendingListSessions = deferred<Reply>();
    h.tap({ hubId: "hub-b", sessionId: "sb2", kind: "done", turnId: "t-b2" });
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-b"));
    await removeHub("hub-b");
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
    expect(useMesh.getState().notificationTarget).toBeNull();
  });

  it("冷启动与早到事件只处理一次，移除来源不误开默认主机，汇总与归档安全退化", async () => {
    const sArch = testSession("s-arch", "已归档会话", BASE_TS + 1_000, { archived: true });
    const sLive = testSession("s-live", "活跃会话", BASE_TS + 2_000);
    const coldTarget: NotifyTarget = {
      hubId: "hub-b",
      sessionId: "s-arch",
      kind: "done",
      turnId: "t-old-page",
    };
    const hubsDeferred = deferred<HubEntry[]>();
    const hubA = makeHub("hub-a", "Hub A");
    const hubB = makeHub("hub-b", "Hub B");
    const h = boot(
      [
        { entry: hubA, sessions: [sLive] },
        { entry: hubB, sessions: [sArch] },
      ],
      { pendingNotification: coldTarget, deferListHubs: hubsDeferred },
    );

    // listHubs 完成前早到事件 + 冷启动 takePendingNotification + 未消费重复触达只执行一次。
    h.tap(coldTarget);
    hubsDeferred.resolve([hubA, hubB]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s-arch"));
    h.tap(coldTarget);
    expect(h.connectCalls).toEqual(["hub-b"]);
    expect(h.invoked.filter(({ command }) => command.type === "archive_session")).toHaveLength(0);
    act(() => selectSession("s-arch"));
    expect(useMesh.getState().notificationTarget).toBeNull();

    // 汇总通知（无 sessionId）与不存在会话：退化至会话列表，保留草稿，不新建不重开。
    useMesh.setState({
      mode: "settings",
      narrowView: "chat",
      drafts: { "s-arch": { text: "保留草稿", images: [] } },
    });
    h.tap({ hubId: "hub-b", kind: "approval" });
    expect(useMesh.getState().mode).toBe("chat");
    expect(useMesh.getState().narrowView).toBe("list");
    expect(useMesh.getState().drafts["s-arch"]?.text).toBe("保留草稿");

    h.tap({ hubId: "hub-b", sessionId: "s-deleted", kind: "failed", turnId: "t-x" });
    expect(useMesh.getState().narrowView).toBe("list");
    expect(h.invoked.filter(({ command }) => command.type === "create_session")).toHaveLength(0);
    expect(h.invoked.filter(({ command }) => command.type === "archive_session")).toHaveLength(0);

    // 冷启动暂存目标来自已移除主机：按正常默认主机启动，绝不把旧 sessionId 落到 Hub A。
    boot([{ entry: hubA, sessions: [sLive] }], {
      pendingNotification: {
        hubId: "hub-gone",
        sessionId: "s-live",
        kind: "done",
        turnId: "t-stale",
      },
    });
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
    expect(useMesh.getState().notificationTarget).toBeNull();
  });

  it("桌面核心重启后只认领一次新通知并继续定位后续点击", async () => {
    const h = boot([
      {
        entry: makeHub("hub-a", "Hub A"),
        sessions: [testSession("s1", "一", BASE_TS + 1), testSession("s2", "二", BASE_TS)],
      },
    ]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));
    vi.mocked(h.bridge.takePendingNotification).mockResolvedValueOnce({
      hubId: "hub-a",
      sessionId: "s2",
      kind: "done",
    });
    act(() => {
      h.restart(1);
      h.restart(1);
    });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s2"));
    expect(h.bridge.takePendingNotification).toHaveBeenCalledTimes(2);
    h.tap({ hubId: "hub-a", sessionId: "s1", kind: "done" });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));
  });

  it("闪断重连期间点击系统通知，重连跳过 sessions 同步后仍自动落位且允许后续再次点击", async () => {
    const s1 = testSession("s1", "当前会话", BASE_TS + 2_000);
    const s2 = testSession("s2", "目标会话", BASE_TS + 1_000, { unread: true });
    const h = boot([{ entry: makeHub("hub-a", "Hub A"), sessions: [s1, s2] }]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));
    const listCountBefore = h.invoked.filter(
      ({ command }) => command.type === "list_sessions",
    ).length;

    // 模拟已同步完成后的同 Hub 闪断重连（lastSeq > 0 -> skipSynced = true 跳过 list_sessions）。
    act(() => {
      h.emit({
        kind: "state_changed",
        hubId: "hub-a",
        connection: { state: "reconnecting", attempt: 1 },
      });
    });

    const target: NotifyTarget = {
      hubId: "hub-a",
      sessionId: "s2",
      kind: "done",
      turnId: "t-reconn",
    };
    h.tap(target);
    expect(useMesh.getState().activeId).toBe("s1");

    act(() => {
      h.emit({
        kind: "state_changed",
        hubId: "hub-a",
        connection: testConnectedState("hub-a", "Hub A", { latestSeq: 12 }),
      });
    });

    await waitFor(() => expect(useMesh.getState().activeId).toBe("s2"));
    expect(useMesh.getState().notificationTarget?.turnId).toBe("t-reconn");
    expect(h.invoked.filter(({ command }) => command.type === "list_sessions").length).toBe(
      listCountBefore,
    );

    // 消费后再次点击同一通知目标可再次触发，不因残留 pending 被 sameTarget 永久拦截。
    act(() => useMesh.setState({ notificationTarget: null, activeId: "s1" }));
    h.tap(target);
    expect(useMesh.getState().activeId).toBe("s2");
    expect(useMesh.getState().notificationTarget?.turnId).toBe("t-reconn");
  });
});
