// 回归测试：连接恢复（BUG-143/758）、已删子会话裁剪（BUG-478）、连接清理与竞态守卫（BUG-949/950/951/955/982/983）与可选字段比对（BUG-978）。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type {
  HubConnectionState,
  HubEntry,
  UpdateConfig,
  UpdateState,
} from "../src/bridge/interface";
import type { CollabChild, Command, Reply, Session } from "../src/protocol";
import {
  collabTurnKey,
  commitCollabSnapshot,
  mergeCollabSnapshot,
  summarizeCollab,
} from "../src/state/collabModel";
import {
  connectHub,
  currentHubEpoch,
  pairHub,
  removeHub,
  startConnection,
} from "../src/state/connection";
import { switchHub } from "../src/state/hubActions";
import { setModel } from "../src/state/modelSwitch";
import {
  cancelAllCacheWrites,
  scheduleShellCacheWrite,
  setOfflineCacheBackend,
} from "../src/state/offlineCache";
import type { OfflineCacheBackend } from "../src/state/offlineCacheIdb";
import { addPendingSend, hasPendingSends } from "../src/state/pendingSends";
import { usePrefs } from "../src/state/prefs";
import { ingest, restoreSessionList, useMesh } from "../src/state/store";
import {
  bumpWebSyncGen,
  getWebSyncGen,
  insertToComposer,
  isWebTargetClosing,
  markWebTargetClosing,
  openWorkspaceCommit,
  openWorkspaceFile,
} from "../src/state/ui";
import {
  createTestBridge,
  defaultHubReply,
  testConnectedState,
  testHub,
  testLink,
} from "./fixtures/bridge";
import {
  deferred,
  flushMicrotasks,
  resetMeshState,
  testEnvelope,
  testSession,
  testTurnFinished,
} from "./fixtures/domain";

const HUB_A = testHub("hub-a", "Hub A");
const HUB_B = testHub("hub-b", "Hub B");

function makeMemoryCacheBackend() {
  const writeShell = vi.fn(async () => undefined);
  const backend: OfflineCacheBackend = {
    readShell: async () => null,
    writeShell,
    deleteShell: async () => undefined,
    readTimeline: async () => null,
    writeTimeline: async () => undefined,
    deleteTimeline: async () => undefined,
    listTimelineMeta: async () => [],
    deleteHub: async () => undefined,
    clearAll: async () => undefined,
  };
  return { backend, writeShell };
}

describe("连接恢复、协作裁剪与清理泄漏专项回归", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    cancelAllCacheWrites();
    setOfflineCacheBackend(makeMemoryCacheBackend().backend);
    resetMeshState();
    usePrefs.setState({ lastHubId: null });
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    cancelAllCacheWrites();
    setOfflineCacheBackend(null);
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("BUG-143: seqRolledBack 递增 hubEpoch 并彻底复位瞬态/面板/在途状态，阻断旧库 RPC 复活已删会话", async () => {
    const oldSess = testSession({ id: "s-old", title: "旧库会话", updated_at: 100 });
    const setModelGate = deferred<Reply>();
    let sessions: Session[] = [oldSess];
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [HUB_A],
      getHubState: async () => testConnectedState("hub-a", "Hub A", { latestSeq: 50 }),
      invoke: async (_hubId, cmd: Command) => {
        if (cmd.type === "set_session_model") return setModelGate.promise;
        return defaultHubReply(cmd, { name: "Hub A", sessions });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().sessions.map((s) => s.id)).toEqual(["s-old"]));

    // 预置活动会话、面板请求、输入框插入信号、乐观发送气泡、在途模型切换与网页同步代际。
    openWorkspaceFile("s-old", "src/app.ts");
    openWorkspaceCommit("s-old", "abc123");
    insertToComposer("s-old", "@src/app.ts");
    addPendingSend({ key: "ps-1", sessionId: "s-old", text: "旧库在途消息", images: [], ts: 1 });
    markWebTargetClosing("s-old", "t-old");
    const webGenBefore = bumpWebSyncGen("s-old");
    const pendingModel = setModel("s-old", "gpt-5-mini", null, false, false);
    const epochBefore = currentHubEpoch();
    expect(hasPendingSends("s-old")).toBe(true);
    expect(isWebTargetClosing("s-old", "t-old")).toBe(true);

    // 服务端 DB 重建导致 latestSeq 倒退（50 -> 1）且列表清空。
    sessions = [];
    emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 1 }),
    });

    expect(currentHubEpoch()).toBeGreaterThan(epochBefore);
    const after = useMesh.getState();
    expect(after.sessions).toEqual([]);
    expect(after.activeId).toBeNull();
    expect(after.panels).toEqual({});
    expect(after.fileOpenRequest).toBeNull();
    expect(after.gitCommitRequest).toBeNull();
    expect(after.composerInsert).toBeNull();
    expect(hasPendingSends("s-old")).toBe(false);
    expect(isWebTargetClosing("s-old", "t-old")).toBe(false);
    expect(getWebSyncGen("s-old")).not.toBe(webGenBefore);

    // 旧库在途 set_session_model 晚回包不得复活已删会话 s-old。
    setModelGate.resolve({ type: "session", ...oldSess, model: "gpt-5-mini", updated_at: 200 });
    await pendingModel;
    await flushMicrotasks();
    expect(useMesh.getState().sessions).toEqual([]);
  });

  it("BUG-478: 权威 list_sessions 与 get_collab_snapshot([]) 彻底裁剪已删 waiting_approval 子会话", () => {
    const parent = testSession({ id: "p1", title: "父会话", status: "idle", updated_at: 100 });
    const child = testSession({
      id: "c1",
      parent_id: "p1",
      title: "已删子会话",
      status: "waiting_approval",
      updated_at: 100,
    });
    const collabChild: CollabChild = {
      child_id: "c1",
      title: "已删子会话",
      provider: "codex",
      model: "gpt-5",
      status: "waiting_approval",
      archived: false,
      turns: [
        {
          parent_id: "p1",
          child_id: "c1",
          turn_id: "t1",
          round: 1,
          status: "running",
          start_seq: 1,
          end_seq: null,
          created_at: 100,
          summary: null,
          error: null,
          handled_at: null,
          finished_at: null,
        },
      ],
    };
    const turnKey = collabTurnKey("hub-a", "p1", "c1", "t1");

    // 1. mergeCollabSnapshot / commitCollabSnapshot 按权威空快照彻底移除已删子项及过程缓存。
    expect(mergeCollabSnapshot([collabChild], [])).toEqual([]);
    const committed = commitCollabSnapshot("hub-a", [collabChild], [], {
      [turnKey]: { events: [], hasMore: false, loading: false, loaded: true, error: null },
    });
    expect(committed.collab).toEqual([]);
    expect(committed.collabTurnEvents[turnKey]).toBeUndefined();
    expect(summarizeCollab(committed.collab).waiting).toBe(0);

    // 2. restoreSessionList 收到已移除 c1 的权威列表后，同步裁剪 collabs.p1 与 collabTurnEvents。
    useMesh.setState({
      hubId: "hub-a",
      sessions: [parent, child],
      collabs: { p1: [collabChild] },
      collabTurnEvents: {
        [turnKey]: { events: [], hasMore: false, loading: false, loaded: true, error: null },
      },
    });
    restoreSessionList([parent]);
    expect(useMesh.getState().collabs.p1).toBeUndefined();
    expect(useMesh.getState().collabTurnEvents[turnKey]).toBeUndefined();
    expect(summarizeCollab(useMesh.getState().collabs.p1 ?? []).waiting).toBe(0);
  });

  it("BUG-758: Hub 重启同库恢复时存在 running 子会话不跳过 list_sessions，避免 hasBusyChild 永久静音通知", async () => {
    const parent = testSession({ id: "p1", title: "主会话", status: "idle", updated_at: 100 });
    const childRunning = testSession({
      id: "c1",
      parent_id: "p1",
      title: "子会话",
      status: "running",
      updated_at: 100,
    });
    let serverSessions: Session[] = [parent, childRunning];
    let listCalls = 0;

    const { bridge, emit } = createTestBridge({
      listHubs: async () => [HUB_A],
      getHubState: async () => testConnectedState("hub-a", "Hub A", { latestSeq: 10 }),
      invoke: async (_hubId, cmd: Command) => {
        if (cmd.type === "list_sessions") {
          listCalls += 1;
          return { type: "sessions", sessions: serverSessions };
        }
        return defaultHubReply(cmd, { name: "Hub A", sessions: serverSessions });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(listCalls).toBe(1));
    expect(useMesh.getState().sessions.find((s) => s.id === "c1")?.status).toBe("running");

    // 模拟 Hub 同库重启：reset_busy_sessions 将 c1 复位为 idle 且不发 session_updated，latestSeq 递增。
    serverSessions = [parent, { ...childRunning, status: "idle", updated_at: 200 }];
    emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "reconnecting", attempt: 1 },
    });
    emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 12 }),
    });

    await waitFor(() => expect(listCalls).toBe(2));
    await waitFor(() =>
      expect(useMesh.getState().sessions.find((s) => s.id === "c1")?.status).toBe("idle"),
    );

    // 校准完成后父会话收到 turn_finished 必须正常触发完成提醒，不再被滞留 running 子会话永久静音。
    const alerts = ingest([testEnvelope(13, "p1", testTurnFinished("t-after-restart", true))]);
    expect(alerts.map((a) => a.kind)).toEqual(["done"]);
  });

  it("BUG-949 / BUG-950 / BUG-951: 重复 startConnection 回收旧监听，stop() 取消在途 initUpdater 与防抖缓存写入", async () => {
    vi.useFakeTimers();
    const { backend, writeShell } = makeMemoryCacheBackend();
    setOfflineCacheBackend(backend);

    let sub1Active = 0;
    let back1Active = 0;
    let resume1Active = 0;
    let sub2Active = 0;
    const updStateGate = deferred<UpdateState>();
    const updConfigGate = deferred<UpdateConfig>();
    const checkUpdate1 = vi.fn(async (): Promise<UpdateState> => ({
      status: "up_to_date",
      current: "1.0.0",
    }));

    const h1 = createTestBridge({
      capabilities: { canAutoUpdate: true },
      subscribe: () => {
        sub1Active += 1;
        return () => {
          sub1Active -= 1;
        };
      },
      onBackRequest: () => {
        back1Active += 1;
        return () => {
          back1Active -= 1;
        };
      },
      onHostResume: () => {
        resume1Active += 1;
        return () => {
          resume1Active -= 1;
        };
      },
      getUpdateState: () => updStateGate.promise,
      getUpdateConfig: () => updConfigGate.promise,
      checkUpdate: checkUpdate1,
    });
    const h2 = createTestBridge({
      subscribe: () => {
        sub2Active += 1;
        return () => {
          sub2Active -= 1;
        };
      },
    });

    const stop1 = startConnection(h1.bridge);
    expect(sub1Active).toBe(1);
    expect(back1Active).toBe(1);
    expect(resume1Active).toBe(1);

    // 排队一个防抖离线缓存写入定时器，验证 stop / 重复启动会立即取消它。
    scheduleShellCacheWrite("hub-a", [testSession({ id: "s1" })], "s1");

    // 未调用 stop1 直接再次 startConnection(h2.bridge)：自动回收 h1 的全部监听、取消在途更新与防抖写。
    const stop2 = startConnection(h2.bridge);
    stopConn = stop2;
    expect(sub1Active).toBe(0);
    expect(back1Active).toBe(0);
    expect(resume1Active).toBe(0);
    expect(sub2Active).toBe(1);

    // 晚到的旧 initUpdater 回包绝不再触发 checkUpdate()。
    updStateGate.resolve({ status: "idle", current: "1.0.0" });
    updConfigGate.resolve({ mode: "auto", customUrl: "", autoCheck: true });
    await flushMicrotasks();
    expect(checkUpdate1).not.toHaveBeenCalled();

    // 推进防抖窗口后，先前排队的缓存写入已被取消，不会落盘。
    await vi.advanceTimersByTimeAsync(500);
    expect(writeShell).not.toHaveBeenCalled();

    // 补调旧 stop1() 幂等无副作用，不得误伤 h2 的活跃监听。
    stop1();
    expect(sub2Active).toBe(1);

    // 对 h2 排队缓存写入后调用 stop2()，同样取消全部防抖写定时器。
    scheduleShellCacheWrite("hub-b", [testSession({ id: "s2" })], "s2");
    stop2();
    stopConn = null;
    expect(sub2Active).toBe(0);
    await vi.advanceTimersByTimeAsync(500);
    expect(writeShell).not.toHaveBeenCalled();
  });

  it("BUG-955 / BUG-982: 过期 connectHub 失败静默中止不向新 Hub 弹 Toast；同 Hub 重连失败清空残留身份与 MCP", async () => {
    const connectAGate = deferred<void>();
    let failConnectA = false;
    const linkA = testLink("link-1", "主力 Mac");
    const { bridge } = createTestBridge({
      listHubs: async () => [HUB_A, HUB_B],
      connect: async (hubId) => {
        if (hubId === "hub-a" && failConnectA) return connectAGate.promise;
      },
      getHubState: async (hubId): Promise<HubConnectionState> =>
        testConnectedState(hubId, hubId === "hub-a" ? "Hub A" : "Hub B", {
          link: hubId === "hub-a" ? linkA : null,
          latestSeq: 5,
        }),
      invoke: async (_hubId, cmd: Command) => {
        if (cmd.type === "list_external_mcps") {
          return {
            type: "external_mcps",
            servers: [{ name: "demo", command: "npx", args: [], env: [] }],
          };
        }
        return defaultHubReply(cmd, { name: "Hub A", links: [linkA] });
      },
    });
    stopConn = startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().currentLink?.id).toBe("link-1");
      expect(useMesh.getState().links).toHaveLength(1);
      expect(useMesh.getState().externalMcps).toHaveLength(1);
    });

    // BUG-982: 同 Hub 主动重连失败进入 catch 时清空残留 currentLink / links / externalMcps。
    failConnectA = true;
    const reconnectP = connectHub("hub-a");
    connectAGate.reject({ code: "transport", detail: "同 Hub 重连失败" });
    await expect(reconnectP).rejects.toMatchObject({ code: "transport" });
    expect(useMesh.getState().connection).toEqual({ state: "disconnected", reason: null });
    expect(useMesh.getState().currentLink).toBeNull();
    expect(useMesh.getState().links).toEqual([]);
    expect(useMesh.getState().externalMcps).toEqual([]);

    // BUG-955: switchHub("hub-a") 在途时立刻切往 switchHub("hub-b")，旧 connect("hub-a") reject 不得弹 Toast。
    useMesh.setState({ toasts: [] });
    const staleConnectGate = deferred<void>();
    vi.spyOn(bridge, "connect").mockImplementation(async (hubId) => {
      if (hubId === "hub-a") return staleConnectGate.promise;
    });
    const swA = switchHub("hub-a");
    await switchHub("hub-b");
    expect(useMesh.getState().hubId).toBe("hub-b");
    staleConnectGate.reject({ code: "unknown", detail: "来自旧 Hub A 的延迟报错" });
    await swA;
    await flushMicrotasks();
    expect(useMesh.getState().hubId).toBe("hub-b");
    expect(useMesh.getState().toasts).toEqual([]);
  });

  it("BUG-978: sameSession 双向比对键集，同 updated_at 补全 skip_serializing_if 可选字段不被吞", () => {
    const base = testSession({ id: "s1", updated_at: 500 });
    delete base.pending_summary;
    delete base.auto_compact_threshold;
    useMesh.setState({ hubId: "hub-a", sessions: [base] });

    const withSummary: Session = { ...base, pending_summary: "等待确认执行 shell" };
    ingest([testEnvelope(1, "s1", { type: "session_updated", session: withSummary })]);
    expect(useMesh.getState().sessions[0]?.pending_summary).toBe("等待确认执行 shell");

    const withThreshold: Session = { ...withSummary, auto_compact_threshold: 180_000 };
    ingest([testEnvelope(2, "s1", { type: "session_updated", session: withThreshold })]);
    expect(useMesh.getState().sessions[0]?.auto_compact_threshold).toBe(180_000);
  });

  it("BUG-983: removeHub 的慢 listHubs([]) 晚于新 pairHub 到达时被单调序号守卫丢弃", async () => {
    const slowRemoveList = deferred<HubEntry[]>();
    let listCall = 0;
    const { bridge } = createTestBridge({
      listHubs: async () => {
        listCall += 1;
        if (listCall === 1) return [HUB_A]; // bootstrap
        if (listCall === 2) return slowRemoveList.promise; // removeHub(hub-a) 慢空列表
        return [HUB_B]; // pairHub(hub-b) 快返回新列表
      },
      pairHub: async () => HUB_B,
      getHubState: async (hubId) =>
        testConnectedState(hubId, hubId === "hub-a" ? "Hub A" : "Hub B"),
      invoke: async (_hubId, cmd) => defaultHubReply(cmd),
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(useMesh.getState().hubs.map((h) => h.hubId)).toEqual(["hub-a"]));

    const removing = removeHub("hub-a");
    await waitFor(() => expect(listCall).toBe(2));

    await pairHub("ma1-hub-b");
    expect(useMesh.getState().hubs.map((h) => h.hubId)).toEqual(["hub-b"]);
    expect(useMesh.getState().hubId).toBe("hub-b");
    expect(usePrefs.getState().lastHubId).toBe("hub-b");

    // 慢 removeHub 的空列表随后到达，绝不能覆盖新配对的 hub-b 或清空 lastHubId。
    slowRemoveList.resolve([]);
    await removing;
    expect(useMesh.getState().hubs.map((h) => h.hubId)).toEqual(["hub-b"]);
    expect(usePrefs.getState().lastHubId).toBe("hub-b");
  });
});
