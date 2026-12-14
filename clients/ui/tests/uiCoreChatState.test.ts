// 状态层核心修复回归：网页关标签代际（P1-D5）、设置整表写串行（P1-D8）、同 Hub epoch 复位加载态（P2-11）、
// 会话快照新鲜度合并与 context_updated 折叠（P2-12）、新建续打不粘连（P2-14）、审批/提问去重与更新配置串行（P2-19）。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubConnectionState, UpdateConfig, UpdateState } from "../src/bridge/interface";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import type {
  CdpTargetInfo,
  Command,
  Event as MeshEvent,
  EventEnvelope,
  Reply,
  Session,
} from "../src/protocol";
import {
  answer,
  decide,
  ensureLoaded,
  loadEarlier,
  openNewChat,
  setModel,
  startChat,
  switchSessionAgent,
} from "../src/state/actions";
import { collabTurnKey, loadCollabTurnEvents } from "../src/state/collaboration";
import { connectHub, startConnection } from "../src/state/connection";
import { commitCreatedNewChatDraft } from "../src/state/drafts";
import {
  setProviderAutoCompact,
  setProviderEnabledModels,
  toggleDelegatedModel,
} from "../src/state/hubActions";
import { resetNotificationTarget } from "../src/state/notificationTarget";
import { usePrefs } from "../src/state/prefs";
import {
  captureSessionListToken,
  clearSessionMergeState,
  ingest,
  loadingBuffers,
  recordLocalSessionCreated,
  restoreSessionList,
  useMesh,
} from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import {
  bumpWebSyncGen,
  clearWebTargetSyncState,
  draftOf,
  finishWebTargetClosing,
  getWebSyncGen,
  isWebTargetClosing,
  markWebTargetClosing,
  setDraft,
  syncWebTabs,
} from "../src/state/ui";
import { initUpdater, saveUpdateConfig, useUpdater } from "../src/state/updater";
import {
  createTestBridge,
  defaultHubReply,
  testConnectedState,
  testHub,
  testHubSettings,
} from "./fixtures/bridge";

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
const HUB_B = testHub("hub-b", "Hub B", { lanUrls: ["ws://192.168.1.9:4132/ws"] });

const sess = (id: string, title: string, extra?: Partial<Session>) =>
  makeSession({ id, title, provider: "claude", model: "sonnet", ...extra });

const env = (seq: number, session_id: string, event: MeshEvent): EventEnvelope => ({
  seq,
  ts: 10_000 + seq,
  session_id,
  event,
});

function makeHarness(
  sessionsByHub: Record<string, Session[]>,
  onInvoke?: (hubId: string, cmd: Command) => Promise<Reply> | Reply | undefined,
  hubs = [HUB_A, HUB_B],
) {
  const states = new Map<string, HubConnectionState>();
  const invoked: Array<{ hubId: string; command: Command }> = [];
  const { bridge, emit } = createTestBridge({
    listHubs: async () => hubs,
    connect: async (hubId) => {
      const entry = hubs.find((h) => h.hubId === hubId) ?? HUB_A;
      const st = testConnectedState(entry.hubId, entry.name, { latestSeq: 100 });
      states.set(hubId, st);
      emit({ kind: "state_changed", hubId, connection: st });
    },
    disconnect: async (hubId) => {
      const st: HubConnectionState = { state: "disconnected", reason: null };
      states.set(hubId, st);
      emit({ kind: "state_changed", hubId, connection: st });
    },
    getHubState: async (hubId) => states.get(hubId) ?? { state: "disconnected", reason: null },
    invoke: async (hubId, cmd) => {
      invoked.push({ hubId, command: cmd });
      const custom = onInvoke?.(hubId, cmd);
      if (custom !== undefined) return custom;
      return defaultHubReply(cmd, {
        name: hubId,
        sessions: sessionsByHub[hubId] ?? [],
        providers: PROVIDERS,
      });
    },
  });
  return { bridge, emit, invoked };
}

describe("UI state 核心缺陷回归", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    loadingBuffers.clear();
    clearWebTargetSyncState();
    clearSessionMergeState();
    resetNotificationTarget();
    usePrefs.setState({ lastHubId: null, lastByHub: {} });
    useMesh.setState({
      hubs: [],
      hubId: null,
      connection: { state: "disconnected", reason: null },
      sessions: [],
      activeId: null,
      newChat: null,
      timelines: {},
      sessionLoadErrors: {},
      sessionLoadGen: 0,
      collabTurnEvents: {},
      panels: {},
      drafts: {},
      hubDrafts: {},
      queues: {},
      toasts: [],
      lastSeq: 0,
    });
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    loadingBuffers.clear();
    clearWebTargetSyncState();
    clearSessionMergeState();
    resetNotificationTarget();
    vi.restoreAllMocks();
  });

  it("P1-D5：共享关标签状态与同步代际拦截慢刷新复活，且切 Hub 时清空", async () => {
    const t1: CdpTargetInfo = {
      id: "t1",
      title: "页1",
      url: "https://a.test",
      ws_url: "ws://127.0.0.1:9222/t1",
    };
    const t2: CdpTargetInfo = {
      id: "t2",
      title: "页2",
      url: "https://b.test",
      ws_url: "ws://127.0.0.1:9222/t2",
    };
    syncWebTabs("s1", 9222, [t1, t2], "t1");
    expect(useMesh.getState().panels.s1?.tabs.map((x) => x.cdpTarget?.id)).toEqual(["t1", "t2"]);

    const oldGen = getWebSyncGen("s1");
    markWebTargetClosing("s1", "t1");
    expect(isWebTargetClosing("s1", "t1")).toBe(true);
    // 未传 expectedGen 的旧四参调用也会统一过滤关闭中的 targetId。
    syncWebTabs("s1", 9222, [t1, t2], "t1");
    expect(useMesh.getState().panels.s1?.tabs.map((x) => x.cdpTarget?.id)).toEqual(["t2"]);

    const newGen = bumpWebSyncGen("s1");
    expect(newGen).toBeGreaterThan(oldGen);
    finishWebTargetClosing("s1", "t1");
    expect(isWebTargetClosing("s1", "t1")).toBe(false);
    // 关闭完成后，旧代际的慢列表回包仍会被忽略，绝不复活 t1。
    syncWebTabs("s1", 9222, [t1, t2], null, oldGen);
    expect(useMesh.getState().panels.s1?.tabs.map((x) => x.cdpTarget?.id)).toEqual(["t2"]);

    // 切 Hub 时 clearHubState 会清空关闭中标记与同步代际。
    markWebTargetClosing("s1", "t2");
    const h = makeHarness({ "hub-a": [sess("s1", "A")], "hub-b": [sess("s2", "B")] });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().hubId).toBe("hub-a"));
    await connectHub("hub-b");
    expect(isWebTargetClosing("s1", "t2")).toBe(false);
    expect(getWebSyncGen("s1")).toBe(0);
  });

  it("P1-D8：hubActions 整表设置写操作按 epoch 串行排队，并发跨厂商修改互不覆盖", async () => {
    let serverSettings = testHubSettings("Hub A", {
      idle_minutes: 30,
      enabled_models: {},
      delegated_models: {},
      auto_compact: {},
    });
    const gates = [deferred<Reply>(), deferred<Reply>(), deferred<Reply>(), deferred<Reply>()];
    let writeIdx = 0;
    const payloads: Array<Extract<Command, { type: "update_hub_settings" }>> = [];
    const h = makeHarness({ "hub-a": [sess("s1", "A")], "hub-b": [] }, (_id, cmd) => {
      if (cmd.type === "get_hub_settings") return { type: "hub_settings", ...serverSettings };
      if (cmd.type === "update_hub_settings") {
        payloads.push(cmd);
        const gate = gates[writeIdx++];
        return gate!.promise;
      }
      return undefined;
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().idleMinutes).toBe(30));

    const p1 = setProviderEnabledModels("claude", ["sonnet"]);
    const p2 = setProviderEnabledModels("codex", ["gpt-5"]);
    const p3 = setProviderAutoCompact("claude", "85%");
    const p4 = toggleDelegatedModel("codex", "gpt-5");

    // 串行排队：未完成第 1 次写之前，不会并发发出第 2 次写。
    await Promise.resolve();
    expect(payloads).toHaveLength(1);
    expect(payloads[0]?.enabled_models).toEqual({ claude: ["sonnet"] });
    serverSettings = { ...serverSettings, enabled_models: { claude: ["sonnet"] } };
    gates[0]!.resolve({ type: "hub_settings", ...serverSettings });

    await waitFor(() => expect(payloads).toHaveLength(2));
    expect(payloads[1]?.enabled_models).toEqual({ claude: ["sonnet"], codex: ["gpt-5"] });
    serverSettings = {
      ...serverSettings,
      enabled_models: { claude: ["sonnet"], codex: ["gpt-5"] },
    };
    gates[1]!.resolve({ type: "hub_settings", ...serverSettings });

    await waitFor(() => expect(payloads).toHaveLength(3));
    expect(payloads[2]?.auto_compact).toEqual({ claude: "85%" });
    serverSettings = { ...serverSettings, auto_compact: { claude: "85%" } };
    gates[2]!.resolve({ type: "hub_settings", ...serverSettings });

    await waitFor(() => expect(payloads).toHaveLength(4));
    expect(payloads[3]?.delegated_models).toEqual({ codex: ["gpt-5"] });
    serverSettings = { ...serverSettings, delegated_models: { codex: ["gpt-5"] } };
    gates[3]!.resolve({ type: "hub_settings", ...serverSettings });

    await Promise.all([p1, p2, p3, p4]);
    expect(useMesh.getState().enabledModels).toEqual({ claude: ["sonnet"], codex: ["gpt-5"] });
    expect(useMesh.getState().autoCompact).toEqual({ claude: "85%" });
    expect(useMesh.getState().delegatedModels).toEqual({ codex: ["gpt-5"] });
  });

  it("P2-11：同 Hub 递增 epoch 立即复位 loadingMore 与协作轮次 loading，旧请求收尾不再卡死", async () => {
    const s1 = sess("s1", "主会话");
    const earlierD = deferred<Reply>();
    const nextPage = deferred<Reply>();
    let reads = 0;
    const collabD = deferred<Reply>();
    const h = makeHarness({ "hub-a": [s1] }, (_id, cmd) => {
      if (cmd.type === "get_session" && cmd.before_seq === 10)
        return ++reads === 1 ? earlierD.promise : nextPage.promise;
      if (cmd.type === "get_collab_turn_events") return collabD.promise;
      return undefined;
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    useMesh.setState({
      timelines: {
        s1: { ...EMPTY_TIMELINE, loaded: true, firstSeq: 10, lastSeq: 20, hasMore: true },
      },
    });
    const pEarlier = loadEarlier("s1");
    const pCollab = loadCollabTurnEvents("s1", "c1", "t1");
    const turnKey = collabTurnKey("hub-a", "s1", "c1", "t1");
    expect(useMesh.getState().timelines.s1?.loadingMore).toBe(true);
    expect(useMesh.getState().collabTurnEvents[turnKey]?.loading).toBe(true);

    // 同 Hub 重连递增 epoch：立即复位加载态。
    await connectHub("hub-a");
    expect(useMesh.getState().timelines.s1?.loadingMore).toBe(false);
    expect(useMesh.getState().collabTurnEvents[turnKey]?.loading).toBe(false);

    // 相同游标的新请求先到达，旧代际的 finally 不能误清新请求。
    const nextRead = loadEarlier("s1");
    earlierD.resolve({
      type: "session_detail",
      session: s1,
      events: [],
      has_more: false,
      queue: [],
      pending_approvals: [],
      pending_questions: [],
    });
    collabD.resolve({ type: "collab_turn_events", events: [], has_more: false });
    await Promise.all([pEarlier, pCollab]);
    expect(useMesh.getState().timelines.s1?.loadingMore).toBe(true);
    nextPage.resolve({
      type: "session_detail",
      session: s1,
      events: [env(5, "s1", { type: "user_message", text: "更早", images: [] })],
      has_more: false,
      queue: [],
      pending_approvals: [],
      pending_questions: [],
    });
    await nextRead;
    expect(useMesh.getState().timelines.s1?.firstSeq).toBe(5);
    expect(useMesh.getState().timelines.s1?.loadingMore).toBe(false);
    expect(useMesh.getState().timelines.s1?.loadEarlierFailed).toBe(false);
    expect(useMesh.getState().collabTurnEvents[turnKey]?.loading).toBe(false);
  });

  it("P2-12：restoreSessionList 保留较新会话与在途新建、ensureLoaded 折叠 context_updated、setModel/switch 拒旧快照", async () => {
    const s1Old = sess("s1", "旧标题", {
      updated_at: 1000,
      context_used: 100,
      context_limit: 1000,
    });
    const s1New = sess("s1", "新标题", {
      updated_at: 2000,
      context_used: 100,
      context_limit: 1000,
    });
    const sDeleted = sess("s-del", "已删除", { updated_at: 900 });
    const sCreated = sess("s-new", "在途新建", { updated_at: 2500 });

    useMesh.setState({ hubId: "hub-a", sessions: [s1New, sDeleted] });
    const token = captureSessionListToken();
    recordLocalSessionCreated("s-new");
    useMesh.setState((s) => ({ sessions: [sCreated, ...s.sessions] }));

    // 传入 listToken：s1 保留本地 updated_at 更新的新标题，s-new 保留，s-del 正常删除。
    restoreSessionList([s1Old], token);
    const merged = useMesh.getState().sessions;
    expect(merged.map((x) => x.id)).toEqual(["s-new", "s1"]);
    expect(merged.find((x) => x.id === "s1")?.title).toBe("新标题");

    // ensureLoaded 折叠缓冲中 seq > detailSeq 的 context_updated；setModel/switchSessionAgent 忽略旧快照。
    const detailD = deferred<Reply>();
    const h = makeHarness({ "hub-a": [s1New] }, (_id, cmd) => {
      if (cmd.type === "get_session") return detailD.promise;
      if (cmd.type === "set_session_model") return { type: "session", ...s1Old, model: "haiku" };
      if (cmd.type === "switch_session_agent")
        return { type: "session", ...s1Old, provider: "codex" };
      return undefined;
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(1));

    const pLoad = ensureLoaded("s1");
    ingest([
      env(5, "s1", { type: "context_updated", used: 333, limit: 2000 }),
      env(15, "s1", { type: "context_updated", used: 777, limit: 4000 }),
      env(16, "s1", { type: "context_updated", used: 0, limit: 0, measured: false }),
    ]);
    detailD.resolve({
      type: "session_detail",
      session: s1New,
      events: [env(10, "s1", { type: "user_message", text: "你好", images: [] })],
      has_more: false,
      queue: [],
      pending_approvals: [],
      pending_questions: [],
    });
    await pLoad;
    expect(useMesh.getState().sessions.find((x) => x.id === "s1")).toMatchObject({
      context_used: 777,
      context_limit: 4000,
    });
    ingest([env(17, "s1", { type: "context_updated", used: 1, limit: 9000, measured: false })]);
    expect(useMesh.getState().sessions.find((x) => x.id === "s1")).toMatchObject({
      context_used: 777,
      context_limit: 9000,
    });

    await setModel("s1", "haiku", null, false, false);
    expect(useMesh.getState().sessions.find((x) => x.id === "s1")?.title).toBe("新标题");
    expect(useMesh.getState().sessions.find((x) => x.id === "s1")?.model).toBe("sonnet");

    await switchSessionAgent({
      sessionId: "s1",
      provider: "codex",
      model: "gpt-5",
      effort: null,
      fast: false,
      thinking: false,
    });
    expect(useMesh.getState().sessions.find((x) => x.id === "s1")?.provider).toBe("claude");
  });

  it("P2-14：新建会话提交瞬间乐观清空，等待中续打不带入已发首句；建会话失败无损前置回填", async () => {
    const created = sess("s-created", "");
    let createD = deferred<Reply>();
    const h = makeHarness({ "hub-a": [] }, (_id, cmd) => {
      if (cmd.type === "create_session") return createD.promise;
      if (cmd.type === "send_message") return { type: "ok" };
      return undefined;
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const newInput = {
      provider: "claude" as const,
      model: "sonnet",
      effort: null,
      fast: false,
      thinking: false,
      dir: null,
      permission: "auto" as const,
    };

    // 1. 建会话成功：提交瞬间清空，续打内容单独迁入新会话，绝不残留首句。
    openNewChat({ noDir: true });
    const k1 = useMesh.getState().newChat!.key;
    setDraft(k1, { text: "第一句已发", images: [] });
    const p1 = startChat(k1, newInput, draftOf(k1));
    expect(draftOf(k1)).toEqual({ text: "", images: [] });
    setDraft(k1, { text: "第二句续写", images: [] });
    createD.resolve({ type: "session", ...created });
    expect(await p1).toBe(true);
    expect(draftOf("s-created")).toEqual({ text: "第二句续写", images: [] });

    // 2. 建会话失败：首句无损前置还原到续打文字之前。
    createD = deferred<Reply>();
    openNewChat({ noDir: true });
    const k2 = useMesh.getState().newChat!.key;
    setDraft(k2, { text: "失败首句", images: [] });
    const p2 = startChat(k2, newInput, draftOf(k2));
    expect(draftOf(k2)).toEqual({ text: "", images: [] });
    setDraft(k2, { text: "等待中续打", images: [] });
    createD.reject(new Error("断线"));
    expect(await p2).toBe(false);
    expect(draftOf(k2)).toEqual({ text: "失败首句\n等待中续打", images: [] });

    // 3. commitCreatedNewChatDraft 直接调用兜底剥离已发前缀。
    const sent = { text: "首句", images: [] };
    const patch = commitCreatedNewChatDraft(
      {
        hubId: "hub-a",
        hubs: [HUB_A],
        drafts: { k3: { text: "首句\n仅保留续句", images: [] } },
        newChat: { key: "k3", dir: null, noDir: true },
        hubDrafts: {},
      },
      "hub-a",
      "k3",
      "s-direct",
      sent,
      false,
    );
    expect(patch.drafts?.["s-direct"]).toEqual({ text: "仅保留续句", images: [] });
  });

  it("P2-19：审批/提问按 requestId 防双击去重，且 saveUpdateConfig 串行排队并防初始化旧回包覆盖", async () => {
    const apprD = deferred<Reply>();
    const quesD = deferred<Reply>();
    let apprN = 0;
    let quesN = 0;
    const h = makeHarness({ "hub-a": [sess("s1", "A")] }, (_id, cmd) => {
      if (cmd.type === "respond_approval") return ((apprN += 1), apprD.promise);
      if (cmd.type === "respond_question") return ((quesN += 1), quesD.promise);
      return undefined;
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    const a1 = decide("s1", "ap-1", "allow");
    const a2 = decide("s1", "ap-1", "deny");
    const q1 = answer("s1", "q-1", "确认");
    const q2 = answer("s1", "q-1", "重复");
    expect(apprN).toBe(1);
    expect(quesN).toBe(1);
    apprD.resolve({ type: "ok" });
    quesD.resolve({ type: "ok" });
    await Promise.all([a1, a2, q1, q2]);

    // saveUpdateConfig 串行排队且不会被迟到的 initUpdater getUpdateConfig 回包覆盖。
    const initCfgD = deferred<UpdateConfig>();
    const initStateD = deferred<UpdateState>();
    const checkUpdate = vi.fn(async (): Promise<UpdateState> => ({
      status: "idle",
      current: "1.0.0",
    }));
    const save1D = deferred<UpdateConfig>();
    const save2D = deferred<UpdateConfig>();
    const savedInputs: Array<{ mode: string; customUrl: string; autoCheck: boolean }> = [];
    const { bridge: updBridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: () => initCfgD.promise,
      getUpdateState: () => initStateD.promise,
      checkUpdate,
      setUpdateConfig: (input) => {
        savedInputs.push(input);
        return savedInputs.length === 1 ? save1D.promise : save2D.promise;
      },
    });
    useUpdater.setState({
      config: { mode: "auto", customUrl: "", autoCheck: true, builtinMirrors: [] },
    });
    const pInit = initUpdater(updBridge);
    const pSave1 = saveUpdateConfig({ autoCheck: false });
    const pSave2 = saveUpdateConfig({ mode: "custom", customUrl: "https://mirror.example" });

    await Promise.resolve();
    expect(savedInputs).toHaveLength(0);
    const initial = {
      mode: "custom" as const,
      customUrl: "https://saved.example/",
      autoCheck: true,
    };
    initCfgD.resolve({ ...initial, builtinMirrors: [] });
    await waitFor(() => expect(savedInputs).toHaveLength(1));
    expect(savedInputs[0]).toEqual({ ...initial, autoCheck: false });
    save1D.resolve({ ...initial, autoCheck: false, builtinMirrors: [] });

    await waitFor(() => expect(savedInputs).toHaveLength(2));
    expect(savedInputs[1]).toEqual({
      mode: "custom",
      customUrl: "https://mirror.example",
      autoCheck: false,
    });
    save2D.resolve({
      mode: "custom",
      customUrl: "https://mirror.example",
      autoCheck: false,
      builtinMirrors: [],
    });
    await Promise.all([pSave1, pSave2]);

    // 迟到的初始化状态不得覆写已保存的配置，也不能按旧开关启动检查。
    initStateD.resolve({ status: "idle", current: "1.0.0" });
    await pInit;
    expect(checkUpdate).not.toHaveBeenCalled();
    expect(useUpdater.getState().config).toMatchObject({
      mode: "custom",
      customUrl: "https://mirror.example",
      autoCheck: false,
    });
  });
});
