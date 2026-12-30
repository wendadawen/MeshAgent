// v4 client 终审状态层回归测试：仅测 state 与 bridge，覆盖异步归属、模型偏好、通知、草稿、队列与协作竞态。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubConnectionState, HubEntry, LocalHubStatus } from "../src/bridge/interface";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type {
  CollabChild,
  CollabTurn,
  Command,
  EventEnvelope,
  HubSettings,
  LinkInfo,
  Reply,
  Session,
} from "../src/protocol";
import { decide, ensureLoaded, interrupt, send, setModel } from "../src/state/actions";
import { collabTurnKey } from "../src/state/collabModel";
import { loadCollabTurnEvents } from "../src/state/collaboration";
import { refreshCollabIfDirty } from "../src/state/collabRefresh";
import { connectHub, removeHub, startConnection } from "../src/state/connection";
import {
  setProviderAutoCompact,
  setProviderEnabledModels,
  stopHub,
  toggleProviderModel,
  upgradeLocalHub,
} from "../src/state/hubActions";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { usePrefs } from "../src/state/prefs";
import { ingest, loadingBuffers, restoreSessionList, useMesh } from "../src/state/store";
import { foldEvents } from "../src/state/timeline";
import { setDraft } from "../src/state/ui";
import { testConnectedState, testHub, testHubSettings, testLink } from "./fixtures/bridge";
import {
  deferred,
  resetMeshState,
  testApprovalEvent,
  testDetail,
  testEnvelope,
} from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";

const HUB_A = testHub("hub-a", "Hub A", { lanUrls: ["ws://127.0.0.1:4132/ws"] });
const HUB_B = testHub("hub-b", "Hub B", { lanUrls: ["ws://192.168.1.9:4132/ws"] });
const SELF_LINK: LinkInfo = testLink("l-self", "Mac", { last_seen_at: 2 });

const sess = (id: string, title: string, extra?: Partial<Session>) =>
  makeSession({ id, title, provider: "codex", model: "gpt-5", ...extra });

const connectedOf = (entry: HubEntry): HubConnectionState =>
  testConnectedState(entry.hubId, entry.name, { link: SELF_LINK, latestSeq: 10, latencyMs: 2 });

const env = testEnvelope;

const settingsOf = (name: string, extra?: Partial<HubSettings>): HubSettings =>
  testHubSettings(name, extra);

const detailOf = (session: Session, events: EventEnvelope[] = [], collab?: CollabChild[]): Reply =>
  testDetail(session, events, collab ? { collab } : undefined);

function makeHarness(opts: {
  hubs?: HubEntry[];
  sessionsByHub?: Record<string, Session[]>;
  localHub?: () => Promise<LocalHubStatus>;
  pairHub?: (code: string) => Promise<HubEntry>;
  onInvoke?: (hubId: string, cmd: Command) => Promise<Reply> | Reply | undefined;
}) {
  const h = createMultiHubHarness({
    hubs: opts.hubs ?? [HUB_A, HUB_B],
    sessionsByHub: opts.sessionsByHub,
    providers: PROVIDERS,
    links: [SELF_LINK],
    capabilities: { canStartLocalHub: true, canAutoUpdate: true },
    connectState: (_hubId, entry) => connectedOf(entry),
    pairHub: opts.pairHub ?? (() => HUB_A),
    bridge: {
      localHubStatus: () =>
        opts.localHub
          ? opts.localHub()
          : Promise.resolve({ supported: true, running: true, pairingCode: null }),
    },
    onInvoke: opts.onInvoke ? (hubId, cmd) => opts.onInvoke?.(hubId, cmd) : undefined,
  });
  return { bridge: h.bridge, emit: h.emit, connectCalls: h.connectCalls, setHubs: h.setHubs };
}

describe("client 状态与桥接终审回归", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    resetNotificationTarget();
    loadingBuffers.clear();
    usePrefs.setState({ lastHubId: null, lastByHub: {} });
    resetMeshState();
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
    const req4 = deferred<Reply>();
    let waitGetN = 0;
    const hWait = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [{ ...s1, status: "waiting_approval" }] },
      onInvoke: (_id, cmd) =>
        cmd.type === "get_session"
          ? (waitGetN += 1) === 1
            ? req3.promise
            : req4.promise
          : undefined,
    });
    stopConn();
    stopConn = startConnection(hWait.bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));
    const p3 = ensureLoaded("s1");
    restoreSessionList([{ ...s1, status: "waiting_approval" }]);
    req3.resolve(
      detailOf(s1, [env(1, "s1", { type: "user_message", text: "旧快照", images: [] })]),
    );
    await waitFor(() => expect(waitGetN).toBe(2));
    expect(useMesh.getState().timelines.s1).toBeUndefined();
    req4.resolve(
      detailOf(s1, [env(2, "s1", { type: "user_message", text: "新审批快照", images: [] })]),
    );
    await p3;
    expect(useMesh.getState().timelines.s1?.entries[0]).toMatchObject({
      kind: "user",
      text: "新审批快照",
    });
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
        if (cmd.type === "list_links")
          return (linkN += 1) === 1
            ? slowLinks.promise
            : Promise.reject({ code: "unauthorized", detail: "revoked" });
        if (cmd.type === "list_sessions")
          return (sessN += 1) === 1
            ? slowSess.promise
            : { type: "sessions", sessions: [{ ...s1, title: "最新标题" }] };
        if (cmd.type === "update_hub_settings")
          return ((updated = true), { type: "hub_settings", ...settingsOf("Hub A") });
        if (cmd.type === "set_session_model")
          return {
            type: "session",
            ...s1,
            model: cmd.model,
            effort: cmd.effort,
            fast: cmd.fast ?? s1.fast,
            thinking: cmd.thinking ?? s1.thinking,
            context_tier: cmd.context_tier ?? s1.context_tier,
          };
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().currentLink?.id).toBe(SELF_LINK.id));

    expect(useMesh.getState().idleMinutes).toBeNull();
    await toggleProviderModel("claude", "sonnet");
    await setProviderEnabledModels("claude", ["sonnet"], ["sonnet"]);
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
          last_provider: "agy",
          by_provider: { agy: { model: "gemini-2.5-pro", fast: false, thinking: false } },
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
      env(1, "sa", testApprovalEvent("ap-h", "sa", { tool_name: "bash", summary: "ls" })),
    ]);
    useMesh.setState({ activeId: "sa", timelines: { sa: { ...tl, loaded: true } } });
    const [pInt, pStop, pHist] = [interrupt("sa"), stopHub(), decide("sa", "ap-h", "deny")];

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
          : cmd.type === "get_collab_snapshot" && cmd.parent_id === "p1"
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
      archived: false,
      active_bg_tasks: 0,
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
    expect(pSnap2).toBe(pSnap1);
    expect(snapN).toBe(1);
    snap1.resolve({
      type: "collab_snapshot",
      collab: [child1, { ...child1, child_id: "obsolete" }],
    });
    await waitFor(() => expect(snapN).toBe(2));
    expect(useMesh.getState().collabs.p1?.[0]?.turns.map((t) => t.turn_id)).toEqual([
      "ct-1",
      "ct-2",
    ]);
    snap2.resolve({
      type: "collab_snapshot",
      collab: [
        { ...child1, turns: [{ ...t1, status: "done", end_seq: 20 }, t2] },
        { ...child1, child_id: "c2", title: "子2", turns: [] },
      ],
    });
    await Promise.all([pSnap1, pSnap2]);
    expect(snapN).toBe(2);
    expect(useMesh.getState().collabs.p1?.map((c) => c.child_id)).toEqual(["c1", "c2"]);
    expect(useMesh.getState().collabs.p1?.[0]?.turns.map((t) => t.turn_id)).toEqual([
      "ct-1",
      "ct-2",
    ]);
  });
});
