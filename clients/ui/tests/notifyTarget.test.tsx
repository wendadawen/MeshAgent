// 通知点击定位、跨 Hub 切换等待、冷启动/事件去重、安全退化与纯导航不变量回归测试。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubEntry,
  NotifyTarget,
} from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import { createTauriBridge } from "../src/bridge/tauri";
import type { Command, Event as MeshEvent, EventEnvelope, Reply, Session } from "../src/protocol";
import { openNewChat, selectSession } from "../src/state/actions";
import { removeHub, startConnection } from "../src/state/connection";
import { resetNotificationNavigation } from "../src/state/notificationTarget";
import { useMesh } from "../src/state/store";
import { openSettings } from "../src/state/ui";
import { ChatView } from "../src/views/chat/ChatView";

const tauriInvokeMock = vi.fn();
const tauriListenMock = vi.fn();
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => tauriInvokeMock(...args),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: (...args: unknown[]) => tauriListenMock(...args),
}));

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (err: unknown) => void;
}

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const connectedState = (hubId: string, name: string, latestSeq = 10): HubConnectionState => ({
  state: "connected",
  server: {
    node_id: `node-${hubId}`,
    name,
    version: "0.5.31",
    platform: "macos",
    data_dir: "/tmp",
    log_path: "",
  },
  latestSeq,
  latencyMs: 3,
  via: "lan",
});

const envelopes = (sessionId: string, events: MeshEvent[]): EventEnvelope[] =>
  events.map((event, i) => ({ seq: i + 1, ts: 10_000 + i, session_id: sessionId, event }));

const turnFin = (turn_id: string, ok = true): MeshEvent => ({
  type: "turn_finished",
  turn_id,
  ok,
  interrupted: false,
  error: ok ? null : { code: "turn_failed", detail: "超时" },
  duration_ms: 80,
  wait_ms: 0,
  model: null,
  provider: null,
  usage: null,
});

const approvalEv = (id: string, session_id: string, summary = "echo"): MeshEvent => ({
  type: "approval_requested",
  request: {
    id,
    session_id,
    tool_name: "shell",
    summary,
    detail: null,
    awaiting_parent: false,
    created_at: 1,
  },
});

const makeHub = (hubId: string, name: string): HubEntry => ({
  hubId,
  name,
  lanUrls: ["ws://127.0.0.1:9000"],
  relayUrl: null,
  networkMode: "auto",
});

interface HubFixture {
  entry: HubEntry;
  sessions: Session[];
  eventsBySession: Record<string, EventEnvelope[]>;
  pendingListSessions?: Deferred<Reply>;
}

const BASE_REPLIES: Partial<Record<Command["type"], Reply>> = {
  list_providers: { type: "providers", providers: [] },
  list_links: { type: "links", links: [] },
  list_external_mcps: { type: "external_mcps", servers: [] },
  probe_provider_quotas: { type: "quotas", quotas: [] },
  current_link: {
    type: "link",
    id: "link-1",
    name: "Mac",
    level: "admin",
    created_at: 1,
    last_seen_at: 1,
    online: true,
  },
};

function createHarness(
  fixtures: HubFixture[],
  options?: {
    pendingNotification?: NotifyTarget | null;
    deferConnectFor?: Set<string>;
    deferListHubs?: Deferred<HubEntry[]>;
  },
) {
  let hubs = fixtures.map((f) => f.entry);
  const fixtureMap = new Map(fixtures.map((f) => [f.entry.hubId, f]));
  const listeners = new Set<(event: BridgeEvent) => void>();
  const states = new Map<string, HubConnectionState>();
  const invoked: Array<{ hubId: string; command: Command }> = [];
  const connectCalls: string[] = [];
  let pendingOnce = options?.pendingNotification ?? null;
  const deferConnect = options?.deferConnectFor ?? new Set<string>();
  const connectDeferred = new Map<string, Deferred<void>>();
  const emit = (event: BridgeEvent) => listeners.forEach((fn) => fn(event));
  const tap = (target: NotifyTarget) => act(() => emit({ kind: "notification_clicked", target }));

  const bridge: ClientBridge = {
    ...createMockBridge(),
    capabilities: {
      platform: "macos",
      canStartLocalHub: false,
      canNativeNotify: true,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
    },
    listHubs: () =>
      options?.deferListHubs ? options.deferListHubs.promise : Promise.resolve([...hubs]),
    removeHub: async (hubId) => {
      hubs = hubs.filter((h) => h.hubId !== hubId);
      fixtureMap.delete(hubId);
      states.set(hubId, { state: "disconnected", reason: null });
    },
    connect: async (hubId) => {
      connectCalls.push(hubId);
      const fix = fixtureMap.get(hubId);
      if (!fix) throw new Error("hub_removed");
      if (deferConnect.has(hubId)) {
        const d = deferred<void>();
        connectDeferred.set(hubId, d);
        states.set(hubId, { state: "connecting" });
        await d.promise;
        return;
      }
      const next = connectedState(hubId, fix.entry.name);
      states.set(hubId, next);
      emit({ kind: "state_changed", hubId, connection: next });
    },
    disconnect: async (hubId) => {
      states.set(hubId, { state: "disconnected", reason: null });
    },
    getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
    invoke: async (hubId, command) => {
      invoked.push({ hubId, command });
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
        return {
          type: "session_detail",
          session: { ...session },
          events: fix.eventsBySession[session.id] ?? [],
          has_more: false,
          queue: [],
          pending_approvals: [],
          pending_questions: [],
          collab: [],
        };
      }
      if (command.type === "get_hub_settings") {
        return {
          type: "hub_settings",
          name: fix.entry.name,
          idle_minutes: 0,
          enabled_models: {},
          delegated_models: {},
          auto_compact: {},
          relay_url: null,
        };
      }
      return BASE_REPLIES[command.type] ?? { type: "ok" };
    },
    subscribe: (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    localHubStatus: async () => ({ supported: false, running: false, pairingCode: null }),
    notify: vi.fn().mockResolvedValue(undefined),
    takePendingNotification: vi.fn(async () => {
      const next = pendingOnce;
      pendingOnce = null;
      return next;
    }),
  };

  const finishConnect = (hubId: string) => {
    const fix = fixtureMap.get(hubId);
    if (!fix) return;
    const next = connectedState(hubId, fix.entry.name);
    states.set(hubId, next);
    connectDeferred.get(hubId)?.resolve();
    emit({ kind: "state_changed", hubId, connection: next });
  };

  return { bridge, emit, tap, invoked, connectCalls, finishConnect, fixtureMap };
}

function resetStore() {
  resetNotificationNavigation();
  useMesh.setState({
    hubs: [],
    hubId: null,
    connection: { state: "disconnected", reason: null },
    sessions: [],
    activeId: null,
    newChat: null,
    mode: "chat",
    settingsPage: null,
    narrowView: "chat",
    timelines: {},
    drafts: {},
    notificationTarget: null,
    dialog: null,
    lightbox: null,
    toasts: [],
  });
}

function stubUa(ua: string) {
  Object.defineProperty(navigator, "userAgent", { configurable: true, value: ua });
}

describe("通知点击定位与跨主机导航", () => {
  let stopConn: (() => void) | null = null;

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

  it("tauri 桥在桌面透传 target 并兼容普通通知，移动端 notify 为空操作且支持 takePendingNotification", async () => {
    tauriInvokeMock.mockResolvedValue(null);
    const origUa = navigator.userAgent;

    stubUa("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)");
    const macBridge = createTauriBridge();
    const target: NotifyTarget = {
      hubId: "hub-mac",
      sessionId: "s-1",
      kind: "done",
      turnId: "t-1",
    };
    await macBridge.notify("标题", "已完成");
    expect(tauriInvokeMock).toHaveBeenLastCalledWith("mesh_notify", {
      title: "标题",
      body: "已完成",
    });
    await macBridge.notify("标题", "已完成", target);
    expect(tauriInvokeMock).toHaveBeenLastCalledWith("mesh_notify", {
      title: "标题",
      body: "已完成",
      target,
    });
    tauriInvokeMock.mockResolvedValueOnce(target);
    expect(await macBridge.takePendingNotification?.()).toEqual(target);
    expect(tauriInvokeMock).toHaveBeenLastCalledWith("mesh_take_pending_notification");

    tauriInvokeMock.mockClear();
    stubUa("Mozilla/5.0 (Linux; Android 14; Pixel 8)");
    const androidBridge = createTauriBridge();
    await androidBridge.notify("标题", "等待审批", {
      hubId: "hub-mob",
      sessionId: "s-2",
      kind: "approval",
      requestId: "ap-1",
    });
    expect(tauriInvokeMock).not.toHaveBeenCalled();
    await androidBridge.takePendingNotification?.();
    expect(tauriInvokeMock).toHaveBeenCalledWith("mesh_take_pending_notification");
    stubUa(origUa);
  });

  it("按 turnId/requestId 精准定位成果、失败与待办，已解决/超分页安全退化，且不标已读不重放", async () => {
    const s1 = makeSession({ id: "s1", title: "双轮与审批", unread: true });
    const sDone = makeSession({ id: "s-done", title: "已解决审批会话", unread: true });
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
      { type: "approval_resolved", approval_id: "ap-old", decision: "allow", resolved_by: "human" },
      approvalEv("ap-live", "s1", "echo live"),
      {
        type: "question_requested",
        request: {
          id: "q-live",
          session_id: "s1",
          prompt: "选择发布渠道？",
          options: [{ id: "o1", label: "内测" }],
          items: [],
          deferred: false,
          awaiting_parent: false,
          created_at: 3,
        },
      },
    ]);
    const eventsDone = envelopes("s-done", [
      { type: "turn_started", turn_id: "td1", kind: "chat" },
      approvalEv("ap-done", "s-done", "echo ok"),
      {
        type: "approval_resolved",
        approval_id: "ap-done",
        decision: "allow",
        resolved_by: "human",
      },
      { type: "text_delta", text: "审批后最终答复" },
      turnFin("td1", true),
    ]);
    const h = createHarness([
      {
        entry: makeHub("hub-a", "Hub A"),
        sessions: [s1, sDone],
        eventsBySession: { s1: events1, "s-done": eventsDone },
      },
    ]);
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(2));

    const rectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        if (this.dataset.turnReplyStart && this.closest('[data-turn-id="t1"]'))
          return new DOMRect(0, 320, 600, 120);
        if (this.dataset.turnId === "t-err") return new DOMRect(0, 440, 600, 120);
        if (this.dataset.requestId === "ap-live") return new DOMRect(0, 580, 600, 120);
        if (this.dataset.requestId === "q-live") return new DOMRect(0, 760, 600, 120);
        if (this.dataset.replyStart) return new DOMRect(0, 490, 600, 120);
        return new DOMRect(0, 20, 600, 400);
      });

    const view = render(<ChatView narrow={false} collapsed={false} onExpand={() => {}} />);
    await waitFor(() => expect(useMesh.getState().timelines.s1?.loaded).toBe(true));
    const box = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
    if (!box) throw new Error("缺少滚动容器");

    // 1. 定位非末轮完成答复开头（t1 -> 300）与失败轮次（t-err -> 420）。
    box.scrollTop = 0;
    h.tap({ hubId: "hub-a", sessionId: "s1", kind: "done", turnId: "t1" });
    expect(box.scrollTop).toBe(300);
    expect(useMesh.getState().notificationTarget).toBeNull();

    box.scrollTop = 0;
    h.tap({ hubId: "hub-a", sessionId: "s1", kind: "failed", turnId: "t-err" });
    expect(box.scrollTop).toBe(420);

    // 2. 精准定位未决提问 q-live（740）；已解决审批 ap-old 退化至其他未决卡片 ap-live（560）。
    box.scrollTop = 0;
    h.tap({ hubId: "hub-a", sessionId: "s1", kind: "question", requestId: "q-live" });
    expect(box.scrollTop).toBe(740);

    box.scrollTop = 0;
    h.tap({ hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-old" });
    expect(box.scrollTop).toBe(560);

    // 3. 无其他未决卡片时已解决审批与超分页 turnId 均退化至 [data-reply-start]（470）。
    h.tap({ hubId: "hub-a", sessionId: "s-done", kind: "approval", requestId: "ap-done" });
    await waitFor(() => expect(useMesh.getState().timelines["s-done"]?.loaded).toBe(true));
    const box2 = view.container.querySelector<HTMLElement>('[class*="_scroll_"]');
    if (!box2) throw new Error("缺少 s-done 滚动容器");
    expect(box2.scrollTop).toBe(470);

    box2.scrollTop = 0;
    h.tap({ hubId: "hub-a", sessionId: "s-done", kind: "done", turnId: "t-older-page" });
    expect(box2.scrollTop).toBe(470);

    // 定位全程不得触发已读、审批、回答、发言或归档恢复指令。
    const mutations = h.invoked.filter(({ command }) =>
      [
        "mark_session_read",
        "respond_approval",
        "respond_question",
        "send_message",
        "archive_session",
      ].includes(command.type),
    );
    expect(mutations).toHaveLength(0);

    // 重连不重放点击；用户在当前对话主动操作才触发一次已读。
    box2.scrollTop = 90;
    act(() => {
      h.emit({
        kind: "state_changed",
        hubId: "hub-a",
        connection: { state: "reconnecting", attempt: 1 },
      });
      h.emit({
        kind: "state_changed",
        hubId: "hub-a",
        connection: connectedState("hub-a", "Hub A", 20),
      });
    });
    expect(box2.scrollTop).toBe(90);
    fireEvent.pointerDown(screen.getByText("审批后最终答复"));
    expect(h.invoked.filter(({ command }) => command.type === "mark_session_read")).toHaveLength(1);
    rectSpy.mockRestore();
  });

  it("跨 Hub 切换等待真实状态，已移除配对不打开错误主机，设置态不丢草稿且不抢用户后发选择", async () => {
    const sA = makeSession({ id: "sa1", title: "主机 A 会话" });
    const sB1 = makeSession({ id: "sb1", title: "主机 B 默认会话" });
    const sB2 = makeSession({ id: "sb2", title: "主机 B 目标会话", unread: true });
    const hubBList = deferred<Reply>();
    const h = createHarness(
      [
        { entry: makeHub("hub-a", "Hub A"), sessions: [sA], eventsBySession: { sa1: [] } },
        {
          entry: makeHub("hub-b", "Hub B"),
          sessions: [sB1, sB2],
          eventsBySession: { sb1: [], sb2: [] },
          pendingListSessions: hubBList,
        },
      ],
      { deferConnectFor: new Set(["hub-b"]) },
    );
    stopConn = startConnection(h.bridge);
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

    // 跨 Hub 等待真实 connected 与 list_sessions 就绪后才定位 sb2。
    h.tap({ hubId: "hub-b", sessionId: "sb2", kind: "approval", requestId: "ap-b" });
    expect(useMesh.getState().hubId).toBe("hub-b");
    expect(useMesh.getState().activeId).toBeNull();
    act(() => h.finishConnect("hub-b"));
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    expect(useMesh.getState().activeId).toBeNull();

    hubBList.resolve({ type: "sessions", sessions: [sB1, sB2] });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sb2"));
    expect(useMesh.getState().notificationTarget?.requestId).toBe("ap-b");

    // 用户后发主动新建、进设置或移除目标 Hub 均立即让位，不抢选择也不落到剩余主机。
    act(() => openNewChat());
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

  it("冷启动与早到/重复事件只处理一次，移除来源不误开默认主机，汇总与归档安全退化", async () => {
    const sArch = makeSession({ id: "s-arch", title: "已归档会话", archived: true });
    const sLive = makeSession({ id: "s-live", title: "活跃会话" });
    const coldTarget: NotifyTarget = {
      hubId: "hub-b",
      sessionId: "s-arch",
      kind: "done",
      turnId: "t-old-page",
    };
    const hubsDeferred = deferred<HubEntry[]>();
    const hubA = makeHub("hub-a", "Hub A");
    const hubB = makeHub("hub-b", "Hub B");
    const h = createHarness(
      [
        { entry: hubA, sessions: [sLive], eventsBySession: { "s-live": [] } },
        { entry: hubB, sessions: [sArch], eventsBySession: { "s-arch": [] } },
      ],
      { pendingNotification: coldTarget, deferListHubs: hubsDeferred },
    );

    stopConn = startConnection(h.bridge);
    // listHubs 完成前早到事件 + 冷启动 takePendingNotification + 后续重复事件三路同目标只执行一次。
    h.tap(coldTarget);
    hubsDeferred.resolve([hubA, hubB]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s-arch"));
    act(() => selectSession("s-arch"));
    h.tap(coldTarget);
    expect(h.connectCalls).toEqual(["hub-b"]);
    expect(h.invoked.filter(({ command }) => command.type === "archive_session")).toHaveLength(0);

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
    stopConn();
    resetStore();
    const hRemoved = createHarness(
      [{ entry: hubA, sessions: [sLive], eventsBySession: { "s-live": [] } }],
      {
        pendingNotification: {
          hubId: "hub-gone",
          sessionId: "s-live",
          kind: "done",
          turnId: "t-stale",
        },
      },
    );
    stopConn = startConnection(hRemoved.bridge);
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
    expect(useMesh.getState().notificationTarget).toBeNull();
  });
});
