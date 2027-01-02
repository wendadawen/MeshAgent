// 状态层并发竞态、连接生命周期、更新器、返回栈与辅助状态模块回归测试。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  HubConnectionState,
  HubEntry,
  UpdateConfig,
  UpdateState,
} from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import type { Command, Reply, Session } from "../src/protocol";
import { selectSession, switchSessionAgent } from "../src/state/actions";
import { BACK_PRIORITY, dispatchBack, registerBackHandler } from "../src/state/back";
import { clearCollabRefreshes, refreshCollabIfDirty } from "../src/state/collabRefresh";
import { connectHub, pairHub, removeHub, startConnection } from "../src/state/connection";
import { downloadWorkspaceFile } from "../src/state/downloads";
import { switchHub } from "../src/state/hubActions";
import {
  applyHubName,
  applyHubSettingsReply,
  claimSyncSeq,
  nextSyncSeq,
} from "../src/state/hubSync";
import { clearAllPendingModels, setModel } from "../src/state/modelSwitch";
import {
  cancelAllCacheWrites,
  scheduleShellCacheWrite,
  setOfflineCacheBackend,
} from "../src/state/offlineCache";
import {
  addPendingSend,
  afterNextPaint,
  clearAllPendingSends,
  computePendingImageDigest,
  consumePendingSend,
  hasPendingSends,
  removePendingSend,
  schedulePendingSendCleanup,
} from "../src/state/pendingSends";
import { usePrefs } from "../src/state/prefs";
import {
  clearQueueHeld,
  clearQueueSession,
  isQueueHeld,
  pruneQueueMeta,
  setQueueHeld,
} from "../src/state/queueMeta";
import {
  bumpHubEpoch,
  expectReply,
  invokeWithQuietWait,
  setBridge,
  updateHubNetwork,
} from "../src/state/rpc";
import { reorderPinned, updateQueued } from "../src/state/sessionOps";
import { markSessionRead } from "../src/state/sessionRead";
import { useMesh } from "../src/state/store";
import {
  computeTriageQueue,
  getPingPongTarget,
  recordMruSession,
  resetMruSessions,
} from "../src/state/triage";
import { clearComposerInsert, insertToComposer } from "../src/state/ui";
import { stopUpdater } from "../src/state/updater";
import {
  createTestBridge,
  defaultHubReply,
  testConnectedState,
  testHub,
  testHubSettings,
  testLink,
} from "./fixtures/bridge";
import { deferred, flushMicrotasks, resetMeshState, testSession } from "./fixtures/domain";
import { createMemoryOfflineCacheBackend } from "./fixtures/offlineCacheHarness";

const HUB_A = testHub("hub-a", "Hub A");
const HUB_B = testHub("hub-b", "Hub B");
let stopConn: (() => void) | null = null;

function clearTransientState() {
  cancelAllCacheWrites();
  clearCollabRefreshes();
  clearAllPendingModels();
  clearAllPendingSends();
  clearQueueHeld();
}

beforeEach(() => {
  clearTransientState();
  setOfflineCacheBackend(createMemoryOfflineCacheBackend());
  resetMeshState({
    hubId: "hub-a",
    hubName: "Hub A",
    hubs: [HUB_A],
    connection: testConnectedState("hub-a", "Hub A"),
  });
  resetMruSessions();
  usePrefs.setState({ lastHubId: null });
});

afterEach(() => {
  stopConn?.();
  stopConn = null;
  stopUpdater();
  clearTransientState();
  setOfflineCacheBackend(null);
  setBridge(null);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("downloads、collabRefresh、rpc、hubSync 与会话操作并发守卫", () => {
  it("downloadWorkspaceFile 落盘取消抑成功 Toast、同 epoch 去重且递增 epoch 立即中止允许重试", async () => {
    const [chunkGate, saveGate] = [deferred<Reply>(), deferred<string>()];
    const saveFile = vi.fn(async (input: { chunks: AsyncIterable<string> }) => {
      for await (const _ of input.chunks) void _;
      return saveGate.promise;
    });
    const chunk: Reply = {
      type: "file_chunk",
      file_name: "report.bin",
      mime_type: "application/octet-stream",
      size: 4,
      revision: "rev-1",
      offset: 0,
      data_base64: "AAEC/w==",
    };
    const invoke = vi
      .fn()
      .mockResolvedValueOnce(chunk)
      .mockImplementation(() => chunkGate.promise);
    setBridge({ ...createMockBridge(), invoke, saveFile });

    const p1 = downloadWorkspaceFile("s1", "report.bin", "report.bin");
    await vi.waitFor(() => expect(saveFile).toHaveBeenCalledTimes(1));
    const cancelToast = useMesh.getState().toasts.find((t) => t.action);
    cancelToast?.action?.onClick();
    saveGate.resolve("report.bin");
    await p1;
    expect(useMesh.getState().toasts.some((t) => t.text.includes("已保存到「下载」"))).toBe(false);

    useMesh.setState({ toasts: [] });
    invoke.mockReset().mockImplementation(() => chunkGate.promise);
    const p2 = downloadWorkspaceFile("s2", "slow.bin", "slow.bin");
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledTimes(1));
    await downloadWorkspaceFile("s2", "slow.bin", "slow.bin");
    expect(invoke).toHaveBeenCalledTimes(1);
    bumpHubEpoch();
    const p2Retry = downloadWorkspaceFile("s2", "slow.bin", "slow.bin");
    await p2;
    expect(invoke).toHaveBeenCalledTimes(2);
    chunkGate.reject({ code: "timeout", detail: "超时" });
    await p2Retry;
    expect(useMesh.getState().toasts.some((t) => t.action)).toBe(false);
  });

  it("collabRefresh 闪断恢复脏位；rpc/hubSync 丢弃乱序旧回包、保护协议错误并快重试 connGen", async () => {
    const collabGate = deferred<Reply>();
    setBridge({
      ...createMockBridge(),
      invoke: vi.fn().mockImplementation(() => collabGate.promise),
    });
    useMesh.setState({ collabDirty: { p1: true } });
    const pCollab = refreshCollabIfDirty("p1");
    expect(useMesh.getState().collabDirty.p1).toBeUndefined();
    useMesh.setState({ connection: { state: "reconnecting", attempt: 1 } });
    collabGate.resolve({ type: "collab_snapshot", collab: [] });
    await pCollab;
    expect(useMesh.getState().collabDirty.p1).toBe(true);

    const [slow, fast] = [deferred<HubEntry>(), deferred<HubEntry>()];
    let calls = 0;
    setBridge({
      ...createMockBridge(),
      updateHubNetwork: vi
        .fn()
        .mockImplementation(() => ((calls += 1) === 1 ? slow.promise : fast.promise)),
    });
    const pOld = updateHubNetwork("hub-a", { networkMode: "lan_only" });
    const pNew = updateHubNetwork("hub-a", { networkMode: "relay_only" });
    useMesh.setState({ hubs: [{ ...HUB_A, name: "新主机名" }] });
    fast.resolve({
      ...HUB_A,
      name: "旧名",
      networkMode: "relay_only",
      relayUrl: "wss://relay.example.com",
    });
    await pNew;
    slow.resolve({ ...HUB_A, name: "更旧名", networkMode: "lan_only", relayUrl: null });
    await pOld;
    expect(useMesh.getState().hubs[0]).toMatchObject({
      name: "新主机名",
      networkMode: "relay_only",
      relayUrl: "wss://relay.example.com",
    });

    let caught: unknown = null;
    try {
      expectReply(null as unknown as Reply, "ok");
    } catch (err) {
      caught = err;
    }
    expect(caught).not.toBeInstanceOf(TypeError);
    expect(caught).toMatchObject({ code: "unknown" });

    useMesh.setState({ connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 1 } });
    const invokeFn = vi
      .fn<(cmd: Command) => Promise<Reply>>()
      .mockImplementationOnce(async () => {
        useMesh.setState({ connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 2 } });
        throw { code: "disconnected", detail: "瞬断" };
      })
      .mockResolvedValueOnce({ type: "ok" });
    const start = Date.now();
    const quietReply = await invokeWithQuietWait(
      { type: "mark_session_read", session_id: "s1", updated_at: 1 },
      true,
      invokeFn,
    );
    expect(quietReply).toEqual({ type: "ok" });
    expect(invokeFn).toHaveBeenCalledTimes(2);
    expect(Date.now() - start).toBeLessThan(1_000);

    const writeSeq = nextSyncSeq();
    const readSeq = nextSyncSeq();
    const mkSettings = (name: string) => ({
      type: "hub_settings" as const,
      ...testHubSettings(name, { idle_minutes: 10 }),
    });
    applyHubSettingsReply("hub-a", mkSettings("旧名称"), true, readSeq);
    expect(useMesh.getState().hubName).toBe("旧名称");
    applyHubSettingsReply("hub-a", mkSettings("新名称"), false, writeSeq);
    expect(useMesh.getState().hubName).toBe("新名称");
    expect(claimSyncSeq("links", nextSyncSeq())).toBe(true);
    useMesh.setState({ hubs: [{ ...HUB_A, name: "Hub A" }], hubName: "Hub A" });
    const beforeHubs = useMesh.getState().hubs;
    applyHubName("hub-a", "Hub A");
    expect(useMesh.getState().hubs).toBe(beforeHubs);
  });

  it("triage/MRU 隔离、reorderPinned/updateQueued/markSessionRead/modelSwitch 与 selectSession 脉冲清理", async () => {
    const waitChild = (id: string, parent_id: string, updated_at: number) =>
      testSession({ id, parent_id, status: "waiting_approval", updated_at });
    const p1 = testSession({ id: "p1", updated_at: 100 });
    const c1 = waitChild("c1", "p1", 500);
    const p2 = testSession({ id: "p2", status: "waiting_approval", updated_at: 200 });
    const orphan = waitChild("c-orphan", "p-arch", 600);
    const archP = testSession({ id: "p-arch", archived: true, updated_at: 50 });
    expect(computeTriageQueue([p1, c1], "c1")).toHaveLength(0);
    const qIds = computeTriageQueue([p1, c1, p2, archP, orphan], null).map((i) => i.session.id);
    expect(qIds).toEqual(["c-orphan", "p1", "p2"]);

    const sList = [100, 200, 300].map((updated_at, i) =>
      testSession({ id: `s${i + 1}`, updated_at }),
    );
    recordMruSession("s1");
    recordMruSession("s2");
    expect(getPingPongTarget(sList, "s2")).toBe("s1");
    useMesh.setState({ hubId: "hub-b" });
    expect(getPingPongTarget(sList, "s2")).toBe("s3");
    useMesh.setState({ hubId: "hub-a" });

    useMesh.setState({
      sessions: [
        testSession({ id: "p1", pinned_at: 3000 }),
        testSession({ id: "p2", pinned_at: 2000 }),
      ],
    });
    const [gate, epochGate, qGate] = [deferred<Reply>(), deferred<Reply>(), deferred<Reply>()];
    const invoke = vi.fn().mockImplementation(() => gate.promise);
    setBridge({ ...createMockBridge(), invoke });
    const req = reorderPinned(["p2", "p1"]);
    useMesh.setState((s) => ({
      sessions: s.sessions.map((x) => (x.id === "p1" ? { ...x, pinned_at: null } : x)),
    }));
    gate.resolve({ type: "ok" });
    await req;
    expect(useMesh.getState().sessions.map((x) => x.pinned_at)).toEqual([null, 2000]);

    useMesh.setState({ toasts: [] });
    invoke.mockReset().mockImplementation(() => epochGate.promise);
    const reorderCross = reorderPinned(["p2", "p1"]);
    bumpHubEpoch();
    epochGate.reject({ code: "workspace", detail: "old hub err" });
    await reorderCross;
    expect(useMesh.getState().toasts).toHaveLength(0);

    invoke.mockReset().mockImplementation(() => qGate.promise);
    const [u1, u2] = [updateQueued("p1", "q1", "edit-1"), updateQueued("p1", "q1", "edit-2")];
    expect(invoke).toHaveBeenCalledTimes(1);
    qGate.resolve({ type: "ok" });
    expect(await Promise.all([u1, u2])).toEqual([true, false]);

    const unreadSess = testSession({ id: "s1", unread: true, archived: false, updated_at: 100 });
    useMesh.setState({ sessions: [unreadSess] });
    const readFail = deferred<Reply>();
    const pRead = markSessionRead("s1", { allowHidden: true, invokeFn: () => readFail.promise });
    useMesh.setState({
      sessions: [{ ...unreadSess, unread: false, archived: true, updated_at: 120 }],
    });
    readFail.reject({ code: "timeout", detail: "超时" });
    await pRead;
    expect(useMesh.getState().sessions[0]).toMatchObject({ unread: false, archived: true });

    const initial = testSession({
      id: "s1",
      provider: "agy",
      model: "gemini-2.5-pro",
      updated_at: 1000,
    });
    const sessReply = (patch: Partial<Session>): Reply => ({
      type: "session",
      ...initial,
      ...patch,
    });
    useMesh.setState({ sessions: [initial], modelPrefs: { by_provider: {} } });
    const [switchGate, modelGate] = [deferred<Reply>(), deferred<Reply>()];
    setBridge({
      ...createMockBridge(),
      invoke: vi.fn().mockImplementation((_h: string, cmd: Command) => {
        if (cmd.type === "switch_session_agent") return switchGate.promise;
        if (cmd.type === "set_session_model") return modelGate.promise;
        return Promise.resolve({ type: "ok" });
      }),
    });
    const pSwitch = switchSessionAgent({
      sessionId: "s1",
      provider: "claude",
      model: "sonnet",
      effort: "high",
      fast: false,
      thinking: false,
    });
    const pModel = setModel("s1", "gemini-2.5-flash", null, false, false, null);
    switchGate.resolve(sessReply({ provider: "claude", model: "sonnet", updated_at: 1100 }));
    expect(await pSwitch).toBe(false);
    expect(useMesh.getState().modelPrefs.by_provider.claude).toBeUndefined();
    modelGate.resolve(sessReply({ model: "gemini-2.5-flash", updated_at: 1200 }));
    await pModel;
    expect(useMesh.getState().modelPrefs.by_provider.agy?.model).toBe("gemini-2.5-flash");
    const staleModel = setModel("s1", "gemini-2.5-pro", null, false, false, null);
    modelGate.resolve(sessReply({ model: "gemini-2.5-pro", updated_at: 500 }));
    await staleModel;
    expect(useMesh.getState().modelPrefs.by_provider.agy?.model).toBe("gemini-2.5-flash");

    useMesh.setState({
      activeId: "s1",
      sessions: sList.slice(0, 2),
      fileOpenRequest: { sessionId: "s1", path: "a.ts", tick: 1 },
      gitCommitRequest: { sessionId: "s1", sha: "abc", tick: 1 },
      composerInsert: { sessionId: "s1", text: "@a.ts", tick: 1 },
    });
    selectSession("s2");
    expect(useMesh.getState()).toMatchObject({
      fileOpenRequest: null,
      gitCommitRequest: null,
      composerInsert: null,
    });
  });
});

describe("连接生命周期、主机切换防串台、back 与辅助模块", () => {
  it("重复 startConnection 回收旧监听，stop 取消在途 initUpdater 与防抖缓存写入", async () => {
    vi.useFakeTimers();
    const mem = createMemoryOfflineCacheBackend();
    const writeShell = vi.spyOn(mem, "writeShell");
    setOfflineCacheBackend(mem);

    const counts = [0, 0, 0, 0];
    const track = (i: number) => () => {
      counts[i] = (counts[i] ?? 0) + 1;
      return () => {
        counts[i] = (counts[i] ?? 0) - 1;
      };
    };
    const [updStateGate, updConfigGate] = [deferred<UpdateState>(), deferred<UpdateConfig>()];
    const checkUpdate1 = vi.fn(async (): Promise<UpdateState> => ({
      status: "up_to_date",
      current: "1.0.0",
    }));
    const h1 = createTestBridge({
      capabilities: { canAutoUpdate: true },
      subscribe: track(0),
      onBackRequest: track(1),
      onHostResume: track(2),
      getUpdateState: () => updStateGate.promise,
      getUpdateConfig: () => updConfigGate.promise,
      checkUpdate: checkUpdate1,
    });
    const h2 = createTestBridge({ subscribe: track(3) });

    const stop1 = startConnection(h1.bridge);
    expect(counts).toEqual([1, 1, 1, 0]);
    scheduleShellCacheWrite("hub-a", [testSession({ id: "s1" })], "s1");

    const stop2 = startConnection(h2.bridge);
    stopConn = stop2;
    expect(counts).toEqual([0, 0, 0, 1]);
    updStateGate.resolve({ status: "idle", current: "1.0.0" });
    updConfigGate.resolve({ mode: "auto", customUrl: "", autoCheck: true });
    await flushMicrotasks();
    expect(checkUpdate1).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(500);
    expect(writeShell).not.toHaveBeenCalled();
    stop1();
    expect(counts[3]).toBe(1);

    scheduleShellCacheWrite("hub-b", [testSession({ id: "s2" })], "s2");
    stop2();
    stopConn = null;
    expect(counts[3]).toBe(0);
    await vi.advanceTimersByTimeAsync(500);
    expect(writeShell).not.toHaveBeenCalled();
  });

  it("过期 connectHub 失败与晚回 getHubState 防串台、同 Hub 重连失败清身份、removeHub 不覆盖新 pairHub", async () => {
    const connectAGate = deferred<void>();
    let failConnectA = false;
    const linkA = testLink("link-1", "主力 Mac");
    const hubName = (id: string) => (id === "hub-a" ? "Hub A" : "Hub B");
    const { bridge } = createTestBridge({
      listHubs: async () => [HUB_A, HUB_B],
      connect: async (id) => (id === "hub-a" && failConnectA ? connectAGate.promise : undefined),
      getHubState: async (id): Promise<HubConnectionState> =>
        testConnectedState(id, hubName(id), { link: id === "hub-a" ? linkA : null, latestSeq: 5 }),
      invoke: async (_id, cmd: Command) =>
        cmd.type === "list_external_mcps"
          ? {
              type: "external_mcps",
              servers: [{ name: "demo", command: "npx", args: [], env: [] }],
            }
          : defaultHubReply(cmd, { name: "Hub A", links: [linkA] }),
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().externalMcps).toHaveLength(1));

    failConnectA = true;
    const reconnectP = connectHub("hub-a");
    connectAGate.reject({ code: "transport", detail: "同 Hub 重连失败" });
    await expect(reconnectP).rejects.toMatchObject({ code: "transport" });
    expect(useMesh.getState()).toMatchObject({
      connection: { state: "disconnected", reason: null },
      currentLink: null,
      links: [],
      externalMcps: [],
    });

    useMesh.setState({ toasts: [] });
    const staleConnectGate = deferred<void>();
    vi.spyOn(bridge, "connect").mockImplementation(async (id) =>
      id === "hub-a" ? staleConnectGate.promise : undefined,
    );
    const swA = switchHub("hub-a");
    await switchHub("hub-b");
    staleConnectGate.reject({ code: "unknown", detail: "旧 Hub A 报错" });
    await swA;
    await flushMicrotasks();
    expect(useMesh.getState()).toMatchObject({ hubId: "hub-b", toasts: [] });

    stopConn();
    const staleState = deferred<HubConnectionState>();
    const hLate = createTestBridge({
      listHubs: async () => [HUB_A, HUB_B],
      getHubState: (id) =>
        id === "hub-a"
          ? staleState.promise
          : Promise.resolve(testConnectedState("hub-b", "Hub B", { latestSeq: 42 })),
      invoke: async (id, cmd) =>
        defaultHubReply(cmd, {
          name: hubName(id),
          sessions: [testSession({ id: id === "hub-a" ? "sa" : "sb" })],
        }),
    });
    stopConn = startConnection(hLate.bridge);
    await flushMicrotasks();
    await connectHub("hub-b");
    staleState.resolve(testConnectedState("hub-a", "Hub A 晚回包", { latestSeq: 999 }));
    await flushMicrotasks();
    expect(useMesh.getState()).toMatchObject({ hubId: "hub-b", hubName: "Hub B", lastSeq: 42 });

    stopConn();
    const slowRemoveList = deferred<HubEntry[]>();
    let listCall = 0;
    const hRemove = createTestBridge({
      listHubs: async () =>
        (listCall += 1) === 1 ? [HUB_A] : listCall === 2 ? slowRemoveList.promise : [HUB_B],
      pairHub: async () => HUB_B,
      getHubState: async (id) => testConnectedState(id, hubName(id)),
      invoke: async (_id, cmd) => defaultHubReply(cmd),
    });
    stopConn = startConnection(hRemove.bridge);
    await waitFor(() => expect(useMesh.getState().hubs.map((h) => h.hubId)).toEqual(["hub-a"]));
    const removing = removeHub("hub-a");
    await waitFor(() => expect(listCall).toBe(2));
    await pairHub("ma1-hub-b");
    slowRemoveList.resolve([]);
    await removing;
    expect(useMesh.getState().hubs.map((h) => h.hubId)).toEqual(["hub-b"]);
    expect(usePrefs.getState().lastHubId).toBe("hub-b");
  });

  it("back 栈、composerInsert 队列、pendingSends 与 queueMeta 边界回归", async () => {
    document.body.innerHTML = `<div data-mesh-popover><div role="dialog"></div></div>`;
    const onEsc = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        ev.preventDefault();
        document.body.innerHTML = "";
      }
    };
    document.addEventListener("keydown", onEsc);
    const modalHandler = vi.fn(() => true);
    const offModal = registerBackHandler(modalHandler, BACK_PRIORITY.modal);
    try {
      expect(dispatchBack()).toBe(true);
      expect(modalHandler).not.toHaveBeenCalled();
    } finally {
      document.removeEventListener("keydown", onEsc);
    }
    document.body.innerHTML = `<div id="r"><div role="dialog" aria-modal="true"></div></div><div data-ss-pop></div>`;
    expect(dispatchBack()).toBe(true);
    expect(modalHandler).toHaveBeenCalledTimes(1);
    offModal();
    document.body.innerHTML = `<div data-ss-pop></div>`;
    const viewHandler = vi.fn(() => true);
    const offView = registerBackHandler(viewHandler, BACK_PRIORITY.view);
    expect(dispatchBack()).toBe(true);
    expect(viewHandler).toHaveBeenCalledTimes(1);
    offView();
    document.body.innerHTML = "";

    insertToComposer("s1", "first");
    insertToComposer("s1", "second");
    insertToComposer("s-other", "third");
    const first = useMesh.getState().composerInsert;
    expect(first?.text).toBe("first\nsecond");
    clearComposerInsert(first!.tick);
    const other = useMesh.getState().composerInsert;
    expect(other).toMatchObject({ sessionId: "s-other", text: "third" });
    clearComposerInsert(other!.tick);
    expect(useMesh.getState().composerInsert).toBeNull();

    const [imgA, imgB] = [
      [{ mime_type: "image/png", name: "a.png", data_base64: "AAAA1111" }],
      [{ mime_type: "image/png", name: "b.png", data_base64: "BBBB2222" }],
    ];
    addPendingSend({ key: "k1", sessionId: "s1", text: "", images: imgA, ts: 1, mode: "send" });
    addPendingSend({ key: "k2", sessionId: "s1", text: "", images: imgB, ts: 2, mode: "send" });
    consumePendingSend("s1", "", 1, undefined, computePendingImageDigest(imgB));
    expect(hasPendingSends("s1")).toBe(true);
    removePendingSend("s1", "k1");
    schedulePendingSendCleanup("s1", "k1", 3000);
    expect([hasPendingSends("s1"), hasPendingSends("constructor")]).toEqual([false, false]);
    const protoSend = {
      key: "k3",
      sessionId: "constructor",
      text: "hi",
      images: [],
      ts: 1,
      mode: "send" as const,
    };
    expect(() => addPendingSend(protoSend)).not.toThrow();

    vi.useFakeTimers();
    const cancelRaf = vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => undefined);
    vi.spyOn(window, "requestAnimationFrame").mockReturnValue(42);
    const pPaint = afterNextPaint();
    await vi.advanceTimersByTimeAsync(70);
    await pPaint;
    expect(cancelRaf).toHaveBeenCalledWith(42);

    setQueueHeld("s1", true, 5);
    setQueueHeld("s2", true, 6);
    clearQueueSession("s1");
    pruneQueueMeta(new Set());
    expect([isQueueHeld("s1"), isQueueHeld("s2")]).toEqual([false, false]);
  });
});
