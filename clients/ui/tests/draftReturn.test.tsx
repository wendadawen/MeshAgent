// 跨主机切换、通知跳转、新建暂离、移除配对与并发收尾下的本机内存草稿保护回归测试。

import { act, cleanup, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type {
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubEntry,
  NotifyTarget,
} from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type { Command, ImageAttachment, Reply, Session } from "../src/protocol";
import { openNewChat, selectSession, send, startChat } from "../src/state/actions";
import { connectHub, pairHub, removeHub, startConnection } from "../src/state/connection";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { draftOf, setDraft } from "../src/state/ui";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}
type Deferred<T> = ReturnType<typeof deferred<T>>;

const connectedState = (hubId: string, name: string): HubConnectionState => ({
  state: "connected",
  server: {
    node_id: `node-${hubId}`,
    name,
    version: "0.5.31",
    platform: "macos",
    data_dir: "/tmp",
    log_path: "",
  },
  latestSeq: 1,
  latencyMs: 2,
  via: "lan",
});

const makeHub = (hubId: string, name: string): HubEntry => ({
  hubId,
  name,
  lanUrls: ["ws://127.0.0.1:9000"],
  relayUrl: null,
  networkMode: "auto",
});

const IMG_A: ImageAttachment = { name: "a.png", mime_type: "image/png", data_base64: "QUFB" };
const IMG_NEW_A: ImageAttachment = {
  name: "new-a.png",
  mime_type: "image/png",
  data_base64: "TkVXQQ==",
};
const IMG_B: ImageAttachment = { name: "b.jpg", mime_type: "image/jpeg", data_base64: "QkJC" };

interface HubFixture {
  entry: HubEntry;
  sessions: Session[];
  pendingListSessions?: Deferred<Reply>;
  onInvoke?: (command: Command) => Promise<Reply> | Reply | undefined;
}

function createHarness(fixtures: HubFixture[]) {
  let hubs = fixtures.map((f) => f.entry);
  const fixtureMap = new Map(fixtures.map((f) => [f.entry.hubId, f]));
  const listeners = new Set<(event: BridgeEvent) => void>();
  const states = new Map<string, HubConnectionState>();
  const invoked: Array<{ hubId: string; command: Command }> = [];
  const emit = (event: BridgeEvent) => listeners.forEach((fn) => fn(event));
  const tap = (target: NotifyTarget) => act(() => emit({ kind: "notification_clicked", target }));

  const base = createMockBridge();
  const bridge: ClientBridge = {
    ...base,
    listHubs: async () => [...hubs],
    pairHub: async (code) => {
      const target = fixtureMap.get(code)?.entry ?? makeHub(code, code);
      if (!hubs.some((h) => h.hubId === target.hubId)) hubs = [...hubs, target];
      return target;
    },
    removeHub: async (hubId) => {
      hubs = hubs.filter((h) => h.hubId !== hubId);
      states.delete(hubId);
    },
    connect: async (hubId) => {
      const entry = fixtureMap.get(hubId)?.entry;
      if (!entry) throw new Error("unknown hub");
      const next = connectedState(hubId, entry.name);
      states.set(hubId, next);
      emit({ kind: "state_changed", hubId, connection: next });
    },
    disconnect: async (hubId) => {
      const next: HubConnectionState = { state: "disconnected", reason: null };
      states.set(hubId, next);
      emit({ kind: "state_changed", hubId, connection: next });
    },
    getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
    subscribe: (handler) => {
      listeners.add(handler);
      return () => listeners.delete(handler);
    },
    takePendingNotification: async () => null,
    invoke: async (hubId, command) => {
      invoked.push({ hubId, command });
      const fix = fixtureMap.get(hubId);
      const custom = fix?.onInvoke?.(command);
      if (custom !== undefined) return custom;
      if (command.type === "list_sessions") {
        if (fix?.pendingListSessions) return fix.pendingListSessions.promise;
        return { type: "sessions", sessions: fix?.sessions ?? [] };
      }
      if (command.type === "list_providers") return { type: "providers", providers: PROVIDERS };
      if (command.type === "list_links") return { type: "links", links: [] };
      if (command.type === "list_external_mcps") return { type: "external_mcps", servers: [] };
      if (command.type === "probe_provider_quotas") return { type: "quotas", quotas: [] };
      if (command.type === "current_link") {
        return {
          type: "link",
          id: "link-1",
          name: "Mac",
          level: "admin",
          created_at: 1,
          last_seen_at: 1,
          online: true,
        };
      }
      if (command.type === "get_hub_settings") {
        return {
          type: "hub_settings",
          name: fix?.entry.name ?? hubId,
          idle_minutes: 0,
          enabled_models: {},
          delegated_models: {},
          auto_compact: {},
          model_prefs: {},
          relay_url: null,
        };
      }
      if (command.type === "get_session") {
        const session = fix?.sessions.find((s) => s.id === command.session_id) ?? makeSession();
        return {
          type: "session_detail",
          session,
          events: [],
          has_more: false,
          queue: [],
          pending_approvals: [],
          pending_questions: [],
        };
      }
      return { type: "ok" };
    },
  };

  return { bridge, fixtureMap, invoked, tap };
}

describe("draftReturn 草稿往返保护", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    window.localStorage.clear();
    usePrefs.setState({ lastHubId: null, lastByHub: {} });
    useMesh.setState({
      hubs: [],
      hubId: null,
      connection: { state: "disconnected", reason: null },
      sessions: [],
      activeId: null,
      newChat: null,
      mode: "chat",
      settingsPage: null,
      narrowView: "list",
      timelines: {},
      drafts: {},
      notificationTarget: null,
    });
    resetNotificationTarget();
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    resetNotificationTarget();
    cleanup();
  });

  function boot(fixtures: HubFixture[]) {
    stopConn?.();
    const h = createHarness(fixtures);
    stopConn = startConnection(h.bridge);
    return h;
  }

  it("同 Hub 切会话、即时通知与待决通知跳离新建后，回原会话和新建都能恢复文字与图片且不自动发送", async () => {
    const s1 = makeSession({ id: "s1", title: "会话1", cwd: "/repo-a" });
    const s2 = makeSession({ id: "s2", title: "会话2", cwd: "/repo-a" });
    const pendingList = deferred<Reply>();
    const h = boot([{ entry: makeHub("hub-a", "Hub A"), sessions: [s1, s2] }]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));

    setDraft("s1", { text: "原有草稿", images: [IMG_A] });
    openNewChat({ dir: "/repo-a", noDir: false });
    const firstKey = useMesh.getState().newChat!.key;
    setDraft(firstKey, { text: "新建草稿", images: [IMG_NEW_A] });

    // 同 Hub 即时通知跳到 s2，再切回 s1 与新建都能恢复。
    h.tap({ hubId: "hub-a", sessionId: "s2", kind: "approval", requestId: "req-1" });
    expect(useMesh.getState().activeId).toBe("s2");
    expect(useMesh.getState().newChat).toBeNull();

    selectSession("s1");
    expect(draftOf("s1")).toEqual({ text: "原有草稿", images: [IMG_A] });

    openNewChat();
    expect(useMesh.getState().newChat).toEqual({ key: firstKey, dir: "/repo-a", noDir: false });
    expect(draftOf(firstKey)).toEqual({ text: "新建草稿", images: [IMG_NEW_A] });

    // 手动切去已有会话后再回新建，仍沿用原 key 与内容。
    selectSession("s2");
    expect(useMesh.getState().newChat).toBeNull();
    openNewChat();
    expect(useMesh.getState().newChat?.key).toBe(firstKey);
    expect(draftOf(firstKey)).toEqual({ text: "新建草稿", images: [IMG_NEW_A] });

    // 同 Hub 待决通知（list_sessions 尚在加载）落到 s2 后，再回新建仍保留原 key 与内容。
    const fixA = h.fixtureMap.get("hub-a")!;
    fixA.pendingListSessions = pendingList;
    await connectHub("hub-a");
    h.tap({ hubId: "hub-a", sessionId: "s2", kind: "done", turnId: "t1" });
    pendingList.resolve({ type: "sessions", sessions: [s1, s2] });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("s2"));
    expect(useMesh.getState().newChat).toBeNull();

    openNewChat();
    expect(useMesh.getState().newChat?.key).toBe(firstKey);
    expect(draftOf(firstKey)).toEqual({ text: "新建草稿", images: [IMG_NEW_A] });
    expect(
      h.invoked.filter(
        ({ command }) => command.type === "send_message" || command.type === "create_session",
      ),
    ).toHaveLength(0);
  });

  it("A→B→A 手动与通知切换均恢复文字和图片，同 sessionId 不串台、不落盘且不自动发送", async () => {
    const sSharedA = makeSession({ id: "same-id", title: "A 同名会话", cwd: "/a" });
    const sOtherA = makeSession({ id: "sa2", title: "A 另一会话", cwd: "/a" });
    const sSharedB = makeSession({ id: "same-id", title: "B 同名会话", cwd: "/b" });
    const sOtherB = makeSession({ id: "sb2", title: "B 另一会话", cwd: "/b" });
    const h = boot([
      { entry: makeHub("hub-a", "Hub A"), sessions: [sSharedA, sOtherA] },
      { entry: makeHub("hub-b", "Hub B"), sessions: [sSharedB, sOtherB] },
    ]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));

    setDraft("same-id", { text: "A 主机草稿", images: [IMG_A] });
    openNewChat({ dir: "/a", noDir: false });
    const newKeyA = useMesh.getState().newChat!.key;
    setDraft(newKeyA, { text: "A 新建内容", images: [IMG_NEW_A] });
    expect(JSON.stringify(window.localStorage)).not.toContain("A 主机草稿");
    expect(JSON.stringify(window.localStorage)).not.toContain("QUFB");

    // 手动 A → B：B 同 ID 会话不串用 A 草稿，各自独立编辑。
    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "", images: [] });
    setDraft("same-id", { text: "B 主机草稿", images: [IMG_B] });

    // 手动 B → A：恢复 A 已有会话草稿与新建草稿。
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "A 主机草稿", images: [IMG_A] });
    openNewChat();
    expect(useMesh.getState().newChat).toEqual({ key: newKeyA, dir: "/a", noDir: false });
    expect(draftOf(newKeyA)).toEqual({ text: "A 新建内容", images: [IMG_NEW_A] });

    // 通知 A → B → A：两端草稿互不串台且完整恢复。
    h.tap({ hubId: "hub-b", sessionId: "sb2", kind: "approval", requestId: "ap-b" });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sb2"));
    expect(draftOf("same-id")).toEqual({ text: "B 主机草稿", images: [IMG_B] });

    h.tap({ hubId: "hub-a", sessionId: "sa2", kind: "done", turnId: "t-a" });
    await waitFor(() => expect(useMesh.getState().activeId).toBe("sa2"));
    expect(draftOf("same-id")).toEqual({ text: "A 主机草稿", images: [IMG_A] });
    openNewChat();
    expect(useMesh.getState().newChat?.key).toBe(newKeyA);
    expect(draftOf(newKeyA)).toEqual({ text: "A 新建内容", images: [IMG_NEW_A] });

    expect(
      h.invoked.filter(
        ({ command }) => command.type === "send_message" || command.type === "create_session",
      ),
    ).toHaveLength(0);
  });

  it("移除后台或当前 Hub 立即清理其内存草稿，重配同 ID 不复活且不影响其余 Hub", async () => {
    const sA = makeSession({ id: "same-id", title: "A" });
    const sB = makeSession({ id: "same-id", title: "B" });
    boot([
      { entry: makeHub("hub-a", "Hub A"), sessions: [sA] },
      { entry: makeHub("hub-b", "Hub B"), sessions: [sB] },
    ]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));

    setDraft("same-id", { text: "A 保密草稿", images: [IMG_A] });
    openNewChat({ noDir: true });
    const keyA = useMesh.getState().newChat!.key;
    setDraft(keyA, { text: "A 新建保密", images: [] });

    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    setDraft("same-id", { text: "B 保密草稿", images: [IMG_B] });

    // 切回 A 后移除后台 B：A 不受影响，重配 B 不复活旧草稿。
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    await removeHub("hub-b");
    expect(draftOf("same-id")).toEqual({ text: "A 保密草稿", images: [IMG_A] });

    await pairHub("hub-b");
    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "", images: [] });

    // 给 B 写新草稿后切回 A 并移除当前 A：自动切到 B 时 B 草稿完好，重配 A 不复活。
    setDraft("same-id", { text: "B 留存草稿", images: [IMG_B] });
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    await removeHub("hub-a");
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-b"));
    expect(draftOf("same-id")).toEqual({ text: "B 留存草稿", images: [IMG_B] });

    await pairHub("hub-a");
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "", images: [] });
    openNewChat();
    expect(useMesh.getState().newChat?.key).not.toBe(keyA);
    expect(draftOf(useMesh.getState().newChat!.key)).toEqual({ text: "", images: [] });
  });

  it("跨主机切换时在途发送成功不复活、失败保留；新建并发去重且切走后不后台补发", async () => {
    const sA = makeSession({ id: "same-id", title: "A" });
    const sB = makeSession({ id: "same-id", title: "B" });
    const createdA = makeSession({ id: "created-a", title: "新建A" });
    let sendDeferred = deferred<Reply>();
    let createDeferred = deferred<Reply>();

    const h = boot([
      {
        entry: makeHub("hub-a", "Hub A"),
        sessions: [sA],
        onInvoke: (cmd) => {
          if (cmd.type === "send_message") return sendDeferred.promise;
          if (cmd.type === "create_session") return createDeferred.promise;
          return undefined;
        },
      },
      { entry: makeHub("hub-b", "Hub B"), sessions: [sB] },
    ]);
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));

    // 1. A 发起发送后切到 B（B 有同 ID 同文案草稿），A 成功返回：不误清 B，切回 A 不复活。
    setDraft("same-id", { text: "相同文案", images: [] });
    const sendingOk = send("same-id", "相同文案", []);
    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    setDraft("same-id", { text: "相同文案", images: [] });
    sendDeferred.resolve({ type: "ok" });
    expect(await sendingOk).toBe(true);
    expect(draftOf("same-id").text).toBe("相同文案");

    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "", images: [] });

    // 2. A 发起发送后切到 B，A 发送失败：切回 A 草稿仍在且不自动重发。
    sendDeferred = deferred<Reply>();
    setDraft("same-id", { text: "失败留存", images: [IMG_A] });
    const sendingFail = send("same-id", "失败留存", [IMG_A]);
    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    sendDeferred.reject(new Error("网络断开"));
    expect(await sendingFail).toBe(false);
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("same-id"));
    expect(draftOf("same-id")).toEqual({ text: "失败留存", images: [IMG_A] });

    // 3. 新建首条并发调用只发一次 create_session；在途切到 B 后建会话成功不后台发消息，回 A 落入新会话不复活旧 key。
    openNewChat({ noDir: true });
    const newKey = useMesh.getState().newChat!.key;
    const newDraft = { text: "首发待发", images: [IMG_NEW_A] };
    setDraft(newKey, newDraft);
    const input = {
      provider: "codex" as const,
      model: "mock",
      effort: null,
      fast: false,
      thinking: false,
      dir: null,
      permission: "ask" as const,
    };
    const p1 = startChat(newKey, input, newDraft);
    const p2 = startChat(newKey, input, newDraft);
    expect(await p2).toBe(false);
    expect(h.invoked.filter(({ command }) => command.type === "create_session")).toHaveLength(1);

    await connectHub("hub-b");
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-b"));
    const sendCountBefore = h.invoked.filter(
      ({ command }) => command.type === "send_message",
    ).length;
    createDeferred.resolve({ type: "session", ...createdA });
    expect(await p1).toBe(false);
    expect(h.invoked.filter(({ command }) => command.type === "send_message")).toHaveLength(
      sendCountBefore,
    );

    h.fixtureMap.get("hub-a")!.sessions = [createdA, sA];
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().activeId).toBe("created-a"));
    expect(draftOf("created-a")).toEqual(newDraft);
    openNewChat();
    expect(useMesh.getState().newChat?.key).not.toBe(newKey);
    expect(draftOf(useMesh.getState().newChat!.key)).toEqual({ text: "", images: [] });
  });
});
