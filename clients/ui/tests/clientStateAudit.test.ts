// v4 client 终审状态层回归测试：仅测 state 与 bridge，覆盖异步归属、模型偏好、通知、草稿、队列与协作竞态。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  BridgeEvent,
  ClientBridge,
  HubConnectionState,
  HubEntry,
  LocalHubStatus,
} from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type {
  CollabChild,
  CollabTurn,
  Command,
  Event as MeshEvent,
  EventEnvelope,
  HubSettings,
  LinkInfo,
  Reply,
  Session,
} from "../src/protocol";
import { decideHistory, ensureLoaded, interrupt, send, setModel } from "../src/state/actions";
import {
  collabTurnKey,
  loadCollabTurnEvents,
  refreshCollabIfDirty,
} from "../src/state/collaboration";
import { connectHub, removeHub, startConnection } from "../src/state/connection";
import {
  setProviderAutoCompact,
  setProviderEnabledModels,
  stopHub,
  toggleProviderModel,
  upgradeLocalHub,
} from "../src/state/hubActions";
import { EMPTY_MODEL_PREFS } from "../src/state/modelPrefs";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { usePrefs } from "../src/state/prefs";
import { ingest, loadingBuffers, restoreSessionList, useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import { setDraft } from "../src/state/ui";

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => ((resolve = res), (reject = rej)));
  return { promise, resolve, reject };
}

const hub = (hubId: string, name: string, url: string): HubEntry => ({
  hubId,
  name,
  lanUrls: [url],
  relayUrl: null,
  networkMode: "auto",
});
const HUB_A = hub("hub-a", "Hub A", "ws://127.0.0.1:4132/ws");
const HUB_B = hub("hub-b", "Hub B", "ws://192.168.1.9:4132/ws");
const SELF_LINK: LinkInfo = {
  id: "l-self",
  name: "Mac",
  paired_at: 1,
  last_seen_at: 2,
};

const sess = (id: string, title: string, extra?: Partial<Session>) =>
  makeSession({ id, title, provider: "codex", model: "gpt-5.6-sol", ...extra });

const connectedOf = (entry: HubEntry): HubConnectionState => ({
  state: "connected",
  server: {
    node_id: entry.hubId,
    name: entry.name,
    version: "0.5.31",
    platform: "macos",
    data_dir: "/tmp/mesh",
    log_path: "/tmp/mesh/server.log",
  },
  latestSeq: 10,
  latencyMs: 2,
  via: "lan",
});

const env = (seq: number, session_id: string | null, event: MeshEvent): EventEnvelope => ({
  seq,
  ts: 10_000 + seq,
  session_id,
  event,
});

const settingsOf = (name: string, extra?: Partial<HubSettings>): HubSettings => ({
  name,
  idle_minutes: 15,
  enabled_models: {},
  delegated_models: {},
  auto_compact: {},
  model_prefs: { by_provider: {} },
  relay_url: null,
  ...extra,
});

const detailOf = (
  session: Session,
  events: EventEnvelope[] = [],
  collab?: CollabChild[],
): Reply => ({
  type: "session_detail",
  session,
  events,
  has_more: false,
  queue: [],
  pending_approvals: [],
  pending_questions: [],
  ...(collab ? { collab } : {}),
});

function makeHarness(opts: {
  hubs?: HubEntry[];
  sessionsByHub?: Record<string, Session[]>;
  localHub?: () => Promise<LocalHubStatus>;
  pairHub?: (code: string) => Promise<HubEntry>;
  onInvoke?: (hubId: string, cmd: Command) => Promise<Reply> | Reply | undefined;
}) {
  let hubs = [...(opts.hubs ?? [HUB_A, HUB_B])];
  const listeners = new Set<(e: BridgeEvent) => void>();
  const states = new Map<string, HubConnectionState>();
  const emit = (e: BridgeEvent) => listeners.forEach((fn) => fn(e));
  const connectCalls: string[] = [];
  const base = createMockBridge();

  const bridge: ClientBridge = {
    ...base,
    capabilities: { ...base.capabilities, canStartLocalHub: true, canAutoUpdate: true },
    listHubs: async () => [...hubs],
    pairHub: async (code) => {
      const entry = opts.pairHub ? await opts.pairHub(code) : HUB_A;
      if (!hubs.some((h) => h.hubId === entry.hubId)) hubs = [...hubs, entry];
      return entry;
    },
    removeHub: async (hubId) => {
      hubs = hubs.filter((h) => h.hubId !== hubId);
      states.delete(hubId);
    },
    connect: async (hubId) => {
      connectCalls.push(hubId);
      const st = connectedOf(hubs.find((h) => h.hubId === hubId) ?? HUB_A);
      states.set(hubId, st);
      emit({ kind: "state_changed", hubId, connection: st });
    },
    disconnect: async (hubId) => {
      const st: HubConnectionState = { state: "disconnected", reason: null };
      states.set(hubId, st);
      emit({ kind: "state_changed", hubId, connection: st });
    },
    getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
    subscribe: (fn) => (listeners.add(fn), () => listeners.delete(fn)),
    localHubStatus: () =>
      opts.localHub
        ? opts.localHub()
        : Promise.resolve({ supported: true, running: true, pairingCode: null }),
    startLocalHub: async () => undefined,
    takePendingNotification: async () => null,
    invoke: async (hubId, cmd): Promise<Reply> => {
      const custom = await opts.onInvoke?.(hubId, cmd);
      if (custom) return custom;
      if (cmd.type === "list_sessions")
        return { type: "sessions", sessions: opts.sessionsByHub?.[hubId] ?? [] };
      if (cmd.type === "list_providers") return { type: "providers", providers: PROVIDERS };
      if (cmd.type === "get_hub_settings") return { type: "hub_settings", ...settingsOf(hubId) };
      if (cmd.type === "current_link") return { type: "link", ...SELF_LINK };
      if (cmd.type === "list_links") return { type: "links", links: [SELF_LINK] };
      if (cmd.type === "list_external_mcps") return { type: "external_mcps", servers: [] };
      if (cmd.type === "probe_provider_quotas") return { type: "quotas", quotas: [] };
      return { type: "ok" };
    },
  };
  return { bridge, emit, connectCalls, setHubs: (next: HubEntry[]) => (hubs = next) };
}

describe("client 状态与桥接终审回归", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    resetNotificationTarget();
    loadingBuffers.clear();
    usePrefs.setState({ lastHubId: null, lastByHub: {} });
    useMesh.setState({
      hubs: [],
      hubId: null,
      hubName: "Hub",
      connection: { state: "disconnected", reason: null },
      idleMinutes: null,
      enabledModels: {},
      delegatedModels: {},
      autoCompact: {},
      modelPrefs: EMPTY_MODEL_PREFS,
      currentLink: null,
      links: [],
      externalMcps: [],
      providers: [],
      sessions: [],
      activeId: null,
      newChat: null,
      mode: "chat",
      queues: {},
      timelines: {},
      collabs: {},
      collabDirty: {},
      collabTurnEvents: {},
      drafts: {},
      hubDrafts: {},
      notificationTarget: null,
      toasts: [],
      lastSeq: 0,
      localHubBusy: false,
    });
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    loadingBuffers.clear();
    resetNotificationTarget();
    vi.restoreAllMocks();
  });

  it("ensureLoaded 漏帧/重连失效后丢弃旧回包、不删新缓冲，且旧 seq queue_updated 不覆写 detail.queue", async () => {
    const s1 = sess("s1", "会话1");
    const [req1, req2, req3] = [deferred<Reply>(), deferred<Reply>(), deferred<Reply>()];
    let getN = 0;
    const h = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [s1] },
      onInvoke: (_id, cmd) =>
        cmd.type === "get_session" && cmd.session_id === "s1"
          ? (getN += 1) === 1
            ? req1.promise
            : req2.promise
          : undefined,
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const p1 = ensureLoaded("s1");
    h.emit({ kind: "stream_lagged" });
    const p2 = ensureLoaded("s1");
    ingest([env(51, "s1", { type: "text_delta", text: "实时补充" })]);
    req1.resolve(
      detailOf(s1, [env(10, "s1", { type: "user_message", text: "旧消息", images: [] })]),
    );
    await p1;
    expect(useMesh.getState().timelines.s1).toBeUndefined();
    expect(loadingBuffers.has("s1")).toBe(true);

    ingest([
      env(45, "s1", {
        type: "queue_updated",
        queue: [{ id: "q-stale", text: "旧排队", images: [], queued_at: 1 }],
      }),
    ]);
    req2.resolve(
      detailOf(s1, [
        env(48, "s1", { type: "turn_started", turn_id: "t50", kind: "chat" }),
        env(50, "s1", { type: "text_delta", text: "漏帧后新内容" }),
      ]),
    );
    await p2;
    const turn = useMesh.getState().timelines.s1?.entries[0];
    expect(useMesh.getState().timelines.s1?.lastSeq).toBe(51);
    expect(turn?.kind === "turn" && turn.parts[0]?.kind === "text" ? turn.parts[0].text : "").toBe(
      "漏帧后新内容实时补充",
    );
    expect(useMesh.getState().queues.s1).toEqual([]);

    useMesh.setState({ timelines: {} });
    const hWait = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [{ ...s1, status: "waiting_approval" }] },
      onInvoke: (_id, cmd) => (cmd.type === "get_session" ? req3.promise : undefined),
    });
    stopConn();
    stopConn = startConnection(hWait.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    const p3 = ensureLoaded("s1");
    restoreSessionList([{ ...s1, status: "waiting_approval" }]);
    req3.resolve(
      detailOf(s1, [env(1, "s1", { type: "user_message", text: "旧快照", images: [] })]),
    );
    await p3;
    expect(useMesh.getState().timelines.s1).toBeUndefined();
  });

  it("bootstrap 局部失败不阻塞已存 Hub 加载，且通知点击保持可用", async () => {
    const s1 = sess("s1", "恢复会话");
    const h1 = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [s1] },
      localHub: async () => {
        throw { code: "local_hub_start_failed", detail: "探活超时" };
      },
    });
    stopConn = startConnection(h1.bridge);
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));

    stopConn();
    const h2 = makeHarness({
      hubs: [],
      sessionsByHub: { "hub-a": [s1] },
      localHub: async () => ({ supported: true, running: true, pairingCode: "ma1-expired" }),
      pairHub: async (code) => {
        if (code === "ma1-expired") throw { code: "pairing_code_invalid", detail: "" };
        return HUB_A;
      },
    });
    stopConn = startConnection(h2.bridge);
    await waitFor(() => expect(useMesh.getState().toasts.length).toBeGreaterThan(0));
    h2.setHubs([HUB_A]);
    useMesh.setState({ hubs: [HUB_A] });
    await connectHub("hub-a");
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));
    useMesh.setState({ activeId: null, mode: "settings" });
    h2.emit({
      kind: "notification_clicked",
      target: { hubId: "hub-a", sessionId: "s1", kind: "done", turnId: "t1" },
    });
    expect(useMesh.getState()).toMatchObject({ mode: "chat", activeId: "s1" });
    expect(useMesh.getState().notificationTarget?.sessionId).toBe("s1");
  });

  it("同 Hub 过时设置/权限/会话回包不覆写新状态，且未加载设置前禁止盲写模型/压缩", async () => {
    const s1 = sess("s1", "主会话", {
      provider: "claude",
      model: "sonnet",
      effort: "high",
      context_tier: "1m",
    });
    const [slowSet, slowLinks, slowSess] = [
      deferred<Reply>(),
      deferred<Reply>(),
      deferred<Reply>(),
    ];
    let [setN, linkN, sessN, updated] = [0, 0, 0, false];
    const h = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [s1] },
      onInvoke: (_id, cmd) => {
        if (cmd.type === "get_hub_settings")
          return (setN += 1) === 1
            ? slowSet.promise
            : { type: "hub_settings", ...settingsOf("Hub A") };
        if (cmd.type === "current_link")
          return (linkN += 1) === 1
            ? { type: "link", ...SELF_LINK }
            : Promise.reject({ code: "unauthorized", detail: "revoked" });
        if (cmd.type === "list_links") return slowLinks.promise;
        if (cmd.type === "list_sessions")
          return (sessN += 1) === 1
            ? slowSess.promise
            : { type: "sessions", sessions: [{ ...s1, title: "最新标题" }] };
        if (cmd.type === "update_hub_settings")
          return ((updated = true), { type: "hub_settings", ...settingsOf("Hub A") });
        if (cmd.type === "set_session_model") return { type: "ok" };
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().currentLink?.id).toBe(SELF_LINK.id));

    expect(useMesh.getState().idleMinutes).toBeNull();
    await toggleProviderModel("claude", "sonnet", ["sonnet"]);
    await setProviderEnabledModels("claude", ["sonnet"]);
    expect(await setProviderAutoCompact("claude", "85%")).toBe(false);
    expect(updated).toBe(false);

    useMesh.setState({ sessions: [s1] });
    await setModel("s1", "sonnet", "max", false, false);
    expect(useMesh.getState().modelPrefs.by_provider.claude).toMatchObject({
      effort: "max",
      context_tier: "1m",
    });

    slowSet.resolve({
      type: "hub_settings",
      ...settingsOf("Hub A", {
        idle_minutes: 25,
        model_prefs: {
          last_provider: "cursor",
          by_provider: { cursor: { model: "grok-4.7", fast: false, thinking: false } },
        },
      }),
    });
    await waitFor(() => expect(useMesh.getState().idleMinutes).toBe(25));
    expect(useMesh.getState().modelPrefs.last_provider).toBe("claude");

    h.emit({ kind: "stream_lagged" });
    await waitFor(() => expect(useMesh.getState().currentLink).toBeNull());
    await waitFor(() => expect(useMesh.getState().sessions[0]?.title).toBe("最新标题"));
    slowLinks.resolve({ type: "links", links: [SELF_LINK] });
    slowSess.resolve({ type: "sessions", sessions: [{ ...s1, title: "过期标题" }] });
    await Promise.resolve();
    await Promise.resolve();
    expect(useMesh.getState().links).toEqual([]);
    expect(useMesh.getState().sessions[0]?.title).toBe("最新标题");
  });

  it("跨 Hub 失败不串弹错误、重启同机 Hub 切往远端不误重连，且 hubGen 重启不归零碰撞", async () => {
    const sA = sess("sa", "A");
    const [intD, stopD, sendD, histD] = [
      deferred<Reply>(),
      deferred<Reply>(),
      deferred<Reply>(),
      deferred<Reply>(),
    ];
    const h = makeHarness({
      hubs: [HUB_A, HUB_B],
      sessionsByHub: { "hub-a": [sA], "hub-b": [{ ...sA, title: "B" }] },
      onInvoke: (_id, cmd) =>
        cmd.type === "interrupt_session"
          ? intD.promise
          : cmd.type === "stop_hub"
            ? stopD.promise
            : cmd.type === "send_message"
              ? sendD.promise
              : cmd.type === "respond_approval"
                ? histD.promise
                : undefined,
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions[0]?.id).toBe("sa"));

    const tl = foldEvents([
      env(1, "sa", {
        type: "approval_requested",
        request: {
          id: "ap-h",
          session_id: "sa",
          tool_name: "mesh_history_read",
          summary: "读取历史",
          detail: null,
          history: true,
          created_at: 1,
        },
      }),
    ]);
    const appr = tl.entries[0]?.kind === "turn" ? tl.entries[0].parts[0] : undefined;
    if (appr?.kind !== "approval") throw new Error("missing approval");
    useMesh.setState({ activeId: "sa", timelines: { sa: { ...tl, loaded: true } } });
    const [pInt, pStop, pHist] = [
      interrupt("sa"),
      stopHub(),
      decideHistory("hub-a", "sa", appr, null),
    ];

    await connectHub("hub-b");
    intD.reject({ code: "session_idle", detail: "old-a" });
    stopD.reject({ code: "forbidden", detail: "old-a-stop" });
    await Promise.all([pInt, pStop]);
    expect(useMesh.getState().toasts).toEqual([]);

    await connectHub("hub-a");
    histD.reject({ code: "not_found", detail: "old-history-epoch" });
    await pHist;
    expect(useMesh.getState().toasts).toEqual([]);

    const upStop = deferred<Reply>();
    const hUp = makeHarness({
      hubs: [HUB_A, HUB_B],
      localHub: async () => ({ supported: true, running: false, pairingCode: null }),
      onInvoke: (_id, cmd) => (cmd.type === "stop_hub" ? upStop.promise : undefined),
    });
    stopConn();
    stopConn = startConnection(hUp.bridge);
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
    const pUp = upgradeLocalHub();
    await connectHub("hub-b");
    const callsBefore = hUp.connectCalls.length;
    upStop.resolve({ type: "ok" });
    await pUp;
    expect(hUp.connectCalls.length).toBe(callsBefore);

    const hGen = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [sA] },
      onInvoke: (_id, cmd) => (cmd.type === "send_message" ? sendD.promise : undefined),
    });
    stopConn();
    stopConn = startConnection(hGen.bridge);
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
    setDraft("sa", { text: "旧周期草稿", images: [] });
    const oldSnap = useMesh.getState().drafts.sa!;
    const pSend = send("sa", oldSnap.text, oldSnap.images, false, oldSnap);
    await removeHub("hub-a");
    stopConn();
    hGen.setHubs([HUB_A]);
    stopConn = startConnection(hGen.bridge);
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
    useMesh.setState({ drafts: { sa: oldSnap } });
    sendD.resolve({ type: "ok" });
    await pSend;
    expect(useMesh.getState().drafts.sa).toBe(oldSnap);
  });

  it("协作轮次过程加载中推进终态须标脏重拉，且 refreshCollabIfDirty 不丢实时新轮次与乱序旧回包", async () => {
    const parent = sess("p1", "主会话");
    const c1 = sess("c1", "子1", {
      parent_id: "p1",
      provider: "claude",
      model: "sonnet",
      status: "running",
    });
    const t1: CollabTurn = {
      turn_id: "ct-1",
      parent_id: "p1",
      child_id: "c1",
      round: 1,
      status: "running",
      start_seq: 1,
      end_seq: null,
      summary: null,
      error: null,
      handled_at: null,
      created_at: 100,
      finished_at: null,
    };
    const [evReq, snap1, snap2] = [deferred<Reply>(), deferred<Reply>(), deferred<Reply>()];
    let snapN = 0;
    const h = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [parent, c1] },
      onInvoke: (_id, cmd) =>
        cmd.type === "get_collab_turn_events"
          ? evReq.promise
          : cmd.type === "get_session" && cmd.session_id === "p1"
            ? (snapN += 1) === 1
              ? snap1.promise
              : snap2.promise
            : undefined,
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const child1: CollabChild = {
      child_id: "c1",
      title: "子1",
      provider: "claude",
      model: "sonnet",
      status: "running",
      detached: false,
      archived: false,
      turns: [t1],
    };
    useMesh.setState({ collabs: { p1: [child1] } });

    const pLoad = loadCollabTurnEvents("p1", "c1", "ct-1");
    ingest([
      env(20, "p1", {
        type: "collab_turn_updated",
        turn: { ...t1, status: "done", end_seq: 20, finished_at: 200 },
      }),
    ]);
    evReq.resolve({
      type: "collab_turn_events",
      has_more: false,
      events: [env(1, "c1", { type: "text_delta", text: "前半段" })],
    });
    await pLoad;
    expect(
      useMesh.getState().collabTurnEvents[collabTurnKey("hub-a", "p1", "c1", "ct-1")]?.loaded,
    ).toBe(false);

    useMesh.setState({ collabDirty: { p1: true } });
    const pSnap1 = refreshCollabIfDirty("p1");
    const t2: CollabTurn = { ...t1, turn_id: "ct-2", round: 2, status: "running", start_seq: 30 };
    ingest([env(30, "p1", { type: "collab_turn_updated", turn: t2 })]);
    useMesh.setState({ collabDirty: { p1: true } });
    const pSnap2 = refreshCollabIfDirty("p1");
    snap2.resolve(
      detailOf(
        parent,
        [],
        [
          { ...child1, turns: [{ ...t1, status: "done", end_seq: 20 }, t2] },
          { ...child1, child_id: "c2", title: "子2", turns: [] },
        ],
      ),
    );
    await pSnap2;
    snap1.resolve(detailOf(parent, [], [child1]));
    await pSnap1;
    expect(useMesh.getState().collabs.p1?.map((c) => c.child_id)).toEqual(["c1", "c2"]);
    expect(useMesh.getState().collabs.p1?.[0]?.turns.map((t) => t.turn_id)).toEqual([
      "ct-1",
      "ct-2",
    ]);
  });
});
