// Phase 4-C3 单测：IndexedDB 分层离线缓存、漏帧原地无缝替换与聚焦窗口可点击跳转 Toast 分流。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Reply } from "../src/protocol";
import { ensureLoaded, loadEarlier, selectSession } from "../src/state/actions";
import { connectHub, startConnection } from "../src/state/connection";
import { announceAlerts } from "../src/state/notify";
import {
  activeNotifyToastKeys,
  clearAllNotifyToasts,
  setNotifyToastNavigator,
} from "../src/state/notifyToast";
import {
  cancelAllCacheWrites,
  clearHubOfflineCache,
  readShellCache,
  setOfflineCacheBackend,
  writeShellCacheNow,
} from "../src/state/offlineCache";
import { clearCollabRefreshes, refreshCollabIfDirty } from "../src/state/collabRefresh";
import { reconcilePendingToastsOnReconnect } from "../src/state/connectionRecovery";
import { downloadWorkspaceFile } from "../src/state/downloads";
import { showNotifyToast } from "../src/state/notifyToast";
import {
  beginStreamSwitch,
  clearWatchedStreamSession,
  finishStreamSwitch,
  setStreamUnwatched,
} from "../src/state/streamWatch";
import { resumeQueue, updateQueued } from "../src/state/sessionOps";
import { cancelQueued } from "../src/state/sessionSend";
import { syncLagSeqWatermark } from "../src/state/connectionRecovery";
import { alertBatch } from "../src/state/alertBatch";
import { toast } from "../src/state/store";
import { testConnectedState } from "./fixtures/bridge";
import { loadingBuffers, useMesh } from "../src/state/store";
import { applyTimelineBatch, forgetTimelines, resumeTimeline } from "../src/state/timelineCache";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import {
  resetMeshState,
  testApprovalEvent,
  testQuestionEvent,
  testTurnFinished,
} from "./fixtures/domain";
import {
  HUB_A,
  HUB_B,
  createMemoryOfflineCacheBackend,
  deferred,
  detailOf,
  env,
  makeHarness,
  sess,
} from "./fixtures/offlineCacheHarness";

const origHasFocus = document.hasFocus;
const origHidden = Object.getOwnPropertyDescriptor(document, "hidden");

function setWindowFocus(focused: boolean, hidden = false) {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
  Object.defineProperty(document, "hasFocus", {
    configurable: true,
    value: () => focused,
  });
}

describe("Phase 4-C3: 离线缓存、漏帧原地无缝替换与聚焦 Toast 分流", () => {
  let mem: ReturnType<typeof createMemoryOfflineCacheBackend>;
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    mem = createMemoryOfflineCacheBackend();
    setOfflineCacheBackend(mem);
    clearAllNotifyToasts();
    resetMeshState();
    setWindowFocus(true, false);
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    cancelAllCacheWrites();
    setOfflineCacheBackend(null);
    setNotifyToastNavigator(null);
    clearAllNotifyToasts();
    loadingBuffers.clear();
    if (origHidden) Object.defineProperty(document, "hidden", origHidden);
    else Reflect.deleteProperty(document, "hidden");
    Object.defineProperty(document, "hasFocus", { configurable: true, value: origHasFocus });
    vi.restoreAllMocks();
  });

  it("onStreamLagged 期间旧时间线保留不闪白，新快照到达后原子替换并丢弃过期回包", async () => {
    const s1 = sess("s1", "长对话");
    const lagDetail = deferred<Reply>();
    const staleDetail = deferred<Reply>();
    let getCount = 0;
    const h = makeHarness({
      hubs: [HUB_A, HUB_B],
      sessionsByHub: { "hub-a": [s1], "hub-b": [] },
      onInvoke: (hubId, cmd) => {
        if (hubId === "hub-a" && cmd.type === "get_session" && cmd.session_id === "s1") {
          getCount += 1;
          if (getCount === 1) {
            return detailOf(s1, [
              env(1, "s1", { type: "user_message", text: "旧内容必须保留", images: [] }),
            ]);
          }
          if (getCount === 2) return lagDetail.promise;
          return staleDetail.promise;
        }
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    useMesh.setState({ activeId: "s1" });
    await ensureLoaded("s1");
    expect(useMesh.getState().timelines.s1?.entries).toHaveLength(1);
    expect(useMesh.getState().timelines.s1?.loaded).toBe(true);

    // 触发漏帧恢复：旧条目原地保留（禁止闪白清空），仅置 loaded=false 触发无感补拉
    h.emit({ kind: "stream_lagged" });
    const mid = useMesh.getState();
    expect(mid.timelines.s1?.entries).toHaveLength(1);
    expect(mid.timelines.s1?.loaded).toBe(false);
    expect(mid.sessions[0]?.id).toBe("s1");

    // 重拉回包到达后原子替换
    const refreshP = ensureLoaded("s1");
    lagDetail.resolve(
      detailOf(s1, [
        env(1, "s1", { type: "user_message", text: "旧内容必须保留", images: [] }),
        env(2, "s1", { type: "user_message", text: "漏帧补齐新消息", images: [] }),
      ]),
    );
    await refreshP;
    const after = useMesh.getState();
    expect(after.timelines.s1?.loaded).toBe(true);
    expect(after.timelines.s1?.entries).toHaveLength(2);

    // 切 Hub 前发出的过期 get_session 回包绝不污染新 Hub
    useMesh.setState({
      timelines: { s1: { ...after.timelines.s1!, loaded: false } },
    });
    const switchReq = ensureLoaded("s1");
    await connectHub("hub-b");
    staleDetail.resolve(
      detailOf(s1, [env(9, "s1", { type: "user_message", text: "串台", images: [] })]),
    );
    await switchReq;
    expect(useMesh.getState().hubId).toBe("hub-b");
    expect(useMesh.getState().timelines.s1).toBeUndefined();
  });

  it("聚焦窗口跨会话通知转为可点击跳转 Toast，进入会话/审批解决/失焦行为准确", async () => {
    const s1 = sess("s1", "当前会话");
    const s2 = sess("s2", "后台审批会话");
    const h = makeHarness({ hubs: [HUB_A], sessionsByHub: { "hub-a": [s1, s2] } });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(2));
    useMesh.setState({ activeId: "s1", mode: "chat" });

    const notifySpy = vi.spyOn(h.bridge, "notify");

    // 0. 窗口聚焦 + 非当前会话完成/失败 -> 不弹系统通知，改为应用内可点击跳转 Toast（BUG-755）
    announceAlerts(h.bridge, [
      {
        title: "后台审批会话",
        kind: "done",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s2", kind: "done", turnId: "t-quiet" },
      },
      {
        title: "后台审批会话",
        kind: "failed",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s2", kind: "failed", turnId: "t-err" },
      },
    ]);
    expect(notifySpy).not.toHaveBeenCalled();
    expect(useMesh.getState().toasts).toHaveLength(2);
    expect(useMesh.getState().toasts[0]?.action?.label).toBe("前往查看");
    expect(useMesh.getState().toasts[1]?.action?.label).toBe("前往查看");
    clearAllNotifyToasts();
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 1. 窗口聚焦 + 非当前会话审批请求 -> 弹带「前往查看」的可点击 Toast，不弹系统弹窗
    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [
        env(20, "s2", testApprovalEvent("ap-1", "s2", { summary: "ls", created_at: 20 })),
      ],
    });
    expect(notifySpy).not.toHaveBeenCalled();
    expect(useMesh.getState().toasts).toHaveLength(1);
    expect(useMesh.getState().toasts[0]?.action?.label).toBe("前往查看");
    expect(activeNotifyToastKeys()).toHaveLength(1);

    // 2. 点击「前往查看」自动撤回 Toast 并直达目标会话与 requestId 锚点
    useMesh.getState().toasts[0]?.action?.onClick();
    expect(useMesh.getState().toasts).toHaveLength(0);
    expect(useMesh.getState().activeId).toBe("s2");
    expect(useMesh.getState().notificationTarget?.requestId).toBe("ap-1");

    // 3. 切回 s1 后再次收到 s2 的提问 + 审批 -> 审批解决精准撤回审批条，提问条保留
    selectSession("s1");
    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [
        env(21, "s2", testApprovalEvent("ap-2", "s2", { summary: "pwd", created_at: 21 })),
        env(
          22,
          "s2",
          testQuestionEvent("q-2", "s2", {
            items: [{ id: "i1", prompt: "确认？", options: [], multi_select: false }],
            created_at: 22,
          }),
        ),
      ],
    });
    expect(useMesh.getState().toasts).toHaveLength(2);

    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [
        env(23, "s2", {
          type: "approval_resolved",
          approval_id: "ap-2",
          decision: "allow",
        }),
      ],
    });
    expect(useMesh.getState().toasts).toHaveLength(1);
    expect(useMesh.getState().toasts[0]?.text).toContain("等待回答");

    // 4. 用户进入目标会话 s2 自动撤回剩余过期 Toast
    selectSession("s2");
    expect(useMesh.getState().toasts).toHaveLength(0);
    expect(activeNotifyToastKeys()).toHaveLength(0);

    // 5. 窗口失焦时改为发系统原生通知，不再弹应用内 Toast
    selectSession("s1");
    setWindowFocus(false, true);
    announceAlerts(h.bridge, [
      {
        title: "后台审批会话",
        kind: "done",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s2", kind: "done", turnId: "t-9" },
      },
    ]);
    expect(notifySpy).toHaveBeenCalledTimes(1);
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("loaded=false 禁止合并/翻页，onStreamLagged/turn_finished 撤回 Toast，删 Hub 阻止在途写复活", async () => {
    forgetTimelines();
    const unloaded = {
      ...foldEvents(
        [env(5, "s-u", { type: "user_message", text: "离线占位", images: [] })],
        EMPTY_TIMELINE,
      ),
      loaded: false,
      hasMore: true,
    };
    const ev6 = env(6, "s-u", { type: "user_message", text: "跳号新消息", images: [] });
    expect(applyTimelineBatch("s-u", unloaded, [ev6], true)).toBe(unloaded);
    expect(applyTimelineBatch("s-u", unloaded, [ev6], false)).toBe(unloaded);
    expect(resumeTimeline("s-u", unloaded)).toBe(unloaded);

    const historySpy = vi.fn();
    const s1 = sess("s1", "主会话");
    const s2 = sess("s2", "后台会话");
    const h = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [s1, s2] },
      onInvoke: (_hubId, cmd) => {
        if (cmd.type === "get_session_history") historySpy();
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions).toHaveLength(2));
    useMesh.setState({ activeId: "s1", timelines: { s1: unloaded } });
    await loadEarlier("s1");
    expect(historySpy).not.toHaveBeenCalled();

    // turn_finished(interrupted) 自动撤回挂起审批 Toast
    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [
        env(30, "s2", testApprovalEvent("ap-turn", "s2", { summary: "rm", created_at: 30 })),
      ],
    });
    expect(activeNotifyToastKeys()).toHaveLength(1);
    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [
        env(
          31,
          "s2",
          testTurnFinished("t-1", false, {
            interrupted: true,
            error: null,
            duration_ms: 10,
            provider: "claude",
          }),
        ),
      ],
    });
    expect(activeNotifyToastKeys()).toHaveLength(0);

    // onStreamLagged 自动清理当前 Hub 的过期通知 Toast
    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [
        env(32, "s2", testApprovalEvent("ap-lag", "s2", { summary: "ls", created_at: 32 })),
      ],
    });
    expect(activeNotifyToastKeys()).toHaveLength(1);
    h.emit({ kind: "stream_lagged" });
    expect(activeNotifyToastKeys()).toHaveLength(0);

    // IndexedDB 在途异步写入遇 clearHubOfflineCache 绝不复活已删 Hub
    const writeGate = deferred<void>();
    const slowBackend = createMemoryOfflineCacheBackend();
    const origWriteShell = slowBackend.writeShell;
    slowBackend.writeShell = async (snap) => {
      await writeGate.promise;
      await origWriteShell(snap);
    };
    setOfflineCacheBackend(slowBackend);
    const inFlight = writeShellCacheNow("hub-race", [s1], "s1");
    const clearing = clearHubOfflineCache("hub-race");
    writeGate.resolve();
    await Promise.all([inFlight, clearing]);
    expect(await readShellCache("hub-race")).toBeNull();
  });

  it("重连刷新 localHub、connectHub 守卫乱序 getHubState、stream_lagged 密封水位与 Toast 续期/显式超时", async () => {
    // 1. 重连进入 connected 立即刷新 localHub.running
    let running = false;
    let statusCalls = 0;
    const h = makeHarness({
      hubs: [HUB_A, HUB_B],
      sessionsByHub: { "hub-a": [sess("s1", "主会话")] },
    });
    const bridgeWithLocal = {
      ...h.bridge,
      capabilities: { ...h.bridge.capabilities, canStartLocalHub: true },
    };
    vi.spyOn(bridgeWithLocal, "localHubStatus").mockImplementation(async () => {
      statusCalls += 1;
      return { supported: true, running, pairingCode: null };
    });
    stopConn = startConnection(bridgeWithLocal);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    const callsAfterBoot = statusCalls;
    running = true;
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "reconnecting", attempt: 1 },
    });
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 5 }),
    });
    await waitFor(() => expect(statusCalls).toBeGreaterThan(callsAfterBoot));
    await waitFor(() => expect(useMesh.getState().localHub.running).toBe(true));

    // 2. connectHub 在 await getHubState 期间收到 state_changed，丢弃旧快照不触发假 seqRolledBack
    const oldState = deferred<ReturnType<typeof testConnectedState>>();
    const holdList = deferred<Reply>();
    vi.spyOn(bridgeWithLocal, "connect").mockResolvedValueOnce(undefined);
    vi.spyOn(bridgeWithLocal, "getHubState").mockImplementationOnce(() => oldState.promise);
    const origInvoke = bridgeWithLocal.invoke.bind(bridgeWithLocal);
    vi.spyOn(bridgeWithLocal, "invoke").mockImplementation((hubId, cmd) =>
      cmd.type === "list_sessions" ? holdList.promise : origInvoke(hubId, cmd),
    );
    useMesh.setState({ lastSeq: 50, sessions: [sess("keep", "不得清空")] });
    const reconnectingP = connectHub("hub-a");
    await waitFor(() => expect(bridgeWithLocal.getHubState).toHaveBeenCalledTimes(1));
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 60 }),
    });
    oldState.resolve(testConnectedState("hub-a", "Hub A", { latestSeq: 5 }));
    await reconnectingP;
    expect(useMesh.getState().sessions.map((x) => x.id)).toEqual(["keep"]);
    expect(useMesh.getState().lastSeq).toBe(60);
    holdList.resolve({ type: "sessions", sessions: [sess("s1", "主会话")] });

    // 3. stream_lagged 带 latestSeq 立即密封水位，不再额外回查 getHubState
    const stateSpy = vi.spyOn(bridgeWithLocal, "getHubState");
    stateSpy.mockClear();
    h.emit({ kind: "stream_lagged", hubId: "hub-a", latestSeq: 120 });
    expect(useMesh.getState().lastSeq).toBe(120);
    expect(alertBatch.getLastSeenSeq("hub-a")).toBe(120);
    expect(stateSpy).not.toHaveBeenCalled();

    // 4. syncLagSeqWatermark 推进水位前先刷空 pending 队列
    const flushPending = vi.fn(() => {
      expect(alertBatch.getLastSeenSeq("hub-a")).toBe(120);
    });
    stateSpy.mockResolvedValueOnce(testConnectedState("hub-a", "Hub A", { latestSeq: 150 }));
    syncLagSeqWatermark(
      "hub-a",
      (await import("../src/state/rpc")).currentHubEpoch(),
      flushPending,
    );
    await waitFor(() => expect(alertBatch.getLastSeenSeq("hub-a")).toBe(150));
    expect(flushPending).toHaveBeenCalledTimes(1);

    // 5. 相同 Toast 去重时续期 2.8s 定时器，且不同 detail 不互相隐藏
    stopConn();
    stopConn = null;
    vi.useFakeTimers();
    useMesh.setState({ toasts: [] });
    const id1 = toast("操作失败", "alert", "详情 A", "error");
    toast("操作失败", "alert", "详情 B", "error");
    expect(useMesh.getState().toasts).toHaveLength(2);
    vi.advanceTimersByTime(2000);
    toast("操作失败", "alert", "详情 A", "error");
    vi.advanceTimersByTime(1000);
    expect(useMesh.getState().toasts.some((t) => t.id === id1)).toBe(true);
    vi.advanceTimersByTime(1900);
    expect(useMesh.getState().toasts.some((t) => t.id === id1)).toBe(false);
    vi.useRealTimers();

    // 6. 显式用户操作在线态遇 timeout 如实弹错提示
    const hTimeout = makeHarness({
      hubs: [HUB_A],
      onInvoke: () => Promise.reject({ code: "timeout", detail: "rpc timeout" }),
    });
    stopConn = startConnection(hTimeout.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    useMesh.setState({ toasts: [] });
    await resumeQueue("s1");
    expect(useMesh.getState().toasts.some((t) => t.detail === "rpc timeout")).toBe(true);
    useMesh.setState({ toasts: [] });
    await updateQueued("s1", "q1", "hi");
    expect(useMesh.getState().toasts.some((t) => t.detail === "rpc timeout")).toBe(true);
    useMesh.setState({ toasts: [] });
    await cancelQueued("s1", "q1");
    expect(useMesh.getState().toasts.some((t) => t.detail === "rpc timeout")).toBe(true);
  });

  it("重连对账不误撤新审批 Toast、切 Hub 已落盘保提示、collabRefresh 退避限流、ensureLoaded 后台早退", async () => {
    // 1. reconcilePendingToastsOnReconnect 仅撤发起前已存在的旧审批，不误撤在途新弹出的审批 Toast
    const listGate = deferred<Reply>();
    const h = makeHarness({
      hubs: [HUB_A, HUB_B],
      onInvoke: (_hubId, cmd) => (cmd.type === "list_pending" ? listGate.promise : undefined),
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    showNotifyToast(
      {
        title: "旧会话",
        kind: "approval",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s-old", kind: "approval", requestId: "ap-old" },
      },
      "等待审批",
    );
    const epoch = (await import("../src/state/rpc")).currentHubEpoch();
    reconcilePendingToastsOnReconnect("hub-a", epoch);
    showNotifyToast(
      {
        title: "新会话",
        kind: "approval",
        error: null,
        away: true,
        target: { hubId: "hub-a", sessionId: "s-new", kind: "approval", requestId: "ap-new" },
      },
      "等待审批",
    );
    listGate.resolve({ type: "pending", approvals: [], questions: [] });
    await waitFor(() => expect(activeNotifyToastKeys()).toEqual(["req:hub-a\0s-new\0ap-new"]));

    // 2. downloads.ts：saveNativeFile 返回已保存文件名后即使期间切 Hub 仍保留成功提示
    const saveGate = deferred<string>();
    const dlBridge = {
      ...h.bridge,
      saveFile: vi.fn(async (input: { chunks: AsyncIterable<string> }) => {
        for await (const _ of input.chunks) void _;
        return saveGate.promise;
      }),
      invoke: vi.fn(async () => ({
        type: "file_chunk" as const,
        file_name: "done.bin",
        mime_type: "application/octet-stream",
        size: 4,
        revision: "r1",
        offset: 0,
        data_base64: "AAEC/w==",
      })),
    };
    const { setBridge } = await import("../src/state/rpc");
    setBridge(dlBridge);
    useMesh.setState({ toasts: [], hubId: "hub-a" });
    const dlP = downloadWorkspaceFile("s1", "done.bin", "done.bin");
    await waitFor(() => expect(dlBridge.saveFile).toHaveBeenCalledTimes(1));
    useMesh.setState({ hubId: "hub-b" });
    saveGate.resolve("done.bin");
    await dlP;
    expect(
      useMesh.getState().toasts.some((t) => t.text.includes("已保存到「下载」：done.bin")),
    ).toBe(true);

    // 3. collabRefresh 连续尾刷最多 3 次即进入退避定时器，不无限紧循环
    let collabCalls = 0;
    setBridge({
      ...h.bridge,
      invoke: vi.fn(async () => {
        collabCalls += 1;
        useMesh.setState((s) => ({ collabDirty: { ...s.collabDirty, p1: true } }));
        return { type: "collab_snapshot" as const, collab: [] };
      }),
    });
    useMesh.setState({
      hubId: "hub-a",
      activeId: "p1",
      connection: testConnectedState("hub-a", "Hub A"),
      collabDirty: { p1: true },
    });
    await refreshCollabIfDirty("p1");
    expect(collabCalls).toBe(3);
    expect(useMesh.getState().collabDirty.p1).toBe(true);
    clearCollabRefreshes();

    // 4. ensureLoaded 从 pendingWatch 醒来后若 !isSessionStreamWatched 直接返回不发 get_session
    const getSessSpy = vi.fn(async () => ({ type: "ok" as const }));
    setBridge({ ...h.bridge, invoke: getSessSpy });
    let releaseWatch!: () => void;
    const watchGate = new Promise<void>((resolve) => {
      releaseWatch = resolve;
    });
    const seq = beginStreamSwitch("s-bg", watchGate);
    useMesh.setState({
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A"),
      timelines: {},
    });
    const loadP = ensureLoaded("s-bg");
    setStreamUnwatched();
    finishStreamSwitch(seq);
    releaseWatch();
    await loadP;
    expect(getSessSpy).not.toHaveBeenCalled();
    clearWatchedStreamSession();
  });
});
