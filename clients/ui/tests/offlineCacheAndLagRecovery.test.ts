// Phase 4-C3 单测：IndexedDB 分层离线缓存、漏帧原地无缝替换与聚焦窗口可点击跳转 Toast 分流。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Reply } from "../src/protocol";
import { ensureLoaded, loadEarlier, selectSession } from "../src/state/actions";
import { usePrefs } from "../src/state/prefs";
import { setBridge } from "../src/state/rpc";
import { connectHub, startConnection } from "../src/state/connection";
import { announceAlerts } from "../src/state/notify";
import { cancelAllCacheWrites, setOfflineCacheBackend } from "../src/state/offlineCache";
import { clearCollabRefreshes, refreshCollabIfDirty } from "../src/state/collabRefresh";
import { downloadWorkspaceFile } from "../src/state/downloads";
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
import { resetMeshState, testApprovalEvent } from "./fixtures/domain";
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

describe("漏帧恢复、重连与通知分流", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    setOfflineCacheBackend(createMemoryOfflineCacheBackend());
    resetMeshState();
    usePrefs.setState({ lastHubId: null });
    setWindowFocus(true, false);
  });

  afterEach(() => {
    stopConn?.();
    setBridge(null);
    vi.useRealTimers();
    stopConn = null;
    cancelAllCacheWrites();
    setOfflineCacheBackend(null);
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
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 窗口失焦时改为发系统原生通知，且始终不弹应用内浮窗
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

  it("loaded=false 禁止合并/翻页", async () => {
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
  });

  it("后台批次溢出时立即标旧并取消翻页", () => {
    const base = { ...EMPTY_TIMELINE, loaded: true, loadingMore: true };
    const overflow = Array.from({ length: 260 }, (_, i) =>
      env(i + 1, "bg", { type: "text_delta", text: "x" }),
    );
    expect(applyTimelineBatch("bg", base, overflow, false)).toMatchObject({
      loaded: false,
      loadingMore: false,
    });
  });

  it("stream_lagged 调用 discardCatchup 丢弃半截补齐审批，杜绝弹出僵尸审批 Toast", async () => {
    // 集成验证 connection.ts::onStreamLagged 不刷出半截 catchupPending
    const s1 = sess("s1", "当前会话");
    const s2 = sess("s2", "后台会话");
    const h = makeHarness({ hubs: [HUB_A], sessionsByHub: { "hub-a": [s1, s2] } });
    stopConn = startConnection(h.bridge);
    await waitFor(() => {
      const st = useMesh.getState();
      expect(st.connection.state).toBe("connected");
      expect(st.sessions).toHaveLength(2);
    });
    useMesh.setState({ activeId: "s1", mode: "chat" });
    const notifySpy = vi.spyOn(h.bridge, "notify");

    // 模拟断线重连进入 catchup 窗口（latestSeq = 100），仅收到 seq=40 的半截审批后触发 stream_lagged
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "reconnecting", attempt: 1 },
    });
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 100 }),
    });
    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [env(40, "s2", testApprovalEvent("ap-zombie", "s2", { created_at: 40 }))],
    });
    expect(useMesh.getState().toasts).toHaveLength(0);

    h.emit({ kind: "stream_lagged", hubId: "hub-a" });
    expect(useMesh.getState().toasts).toHaveLength(0);
    expect(notifySpy).not.toHaveBeenCalled();
  });

  it("重连刷新 localHub、connectHub 守卫乱序 getHubState、stream_lagged 密封水位与 Toast 续期/显式超时", async () => {
    // 启动与首次连接各刷新一次，重连应在冷却结束时另行刷新。
    vi.useFakeTimers();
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
    await vi.advanceTimersByTimeAsync(0);
    expect(useMesh.getState().connection.state).toBe("connected");
    expect(useMesh.getState().hubId).toBe("hub-a");
    expect(statusCalls).toBe(2);
    expect(useMesh.getState().localHub.running).toBe(false);
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "reconnecting", attempt: 1 },
    });
    await vi.advanceTimersByTimeAsync(0);
    expect(statusCalls).toBe(3);
    running = true;
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 10 }),
    });
    await vi.advanceTimersByTimeAsync(999);
    expect(statusCalls).toBe(3);
    expect(useMesh.getState().localHub.running).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    expect(statusCalls).toBe(4);
    expect(useMesh.getState().localHub.running).toBe(true);
    vi.useRealTimers();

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

  it("切 Hub 已落盘保提示、collabRefresh 退避限流、ensureLoaded 后台早退", async () => {
    const h = makeHarness({
      hubs: [HUB_A, HUB_B],
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));

    // downloads.ts：saveNativeFile 返回已保存文件名后即使期间切 Hub 仍保留成功提示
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
