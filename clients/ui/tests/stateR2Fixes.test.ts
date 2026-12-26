// Fix-R2-E 状态层专项回归测试：覆盖 P0-1/P0-2/P1-3/P1-4/P1-5/P1-7/P2 与热路径收口。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Command, Event, Reply } from "../src/protocol";
import { createAlertBatcher } from "../src/state/alertBatch";
import { collabTurnKey } from "../src/state/collabModel";
import { loadCollabTurnEvents } from "../src/state/collaboration";
import { startConnection } from "../src/state/connection";
import {
  clearPersistedDraftsForHub,
  flushPersistedDrafts,
  loadPersistedHubDraft,
  persistHubDraft,
  resetPersistedDraftsForTest,
} from "../src/state/draftPersistence";
import { bindHubFocusSync } from "../src/state/focusSync";
import { applyHubName } from "../src/state/hubSync";
import {
  isPermanentConnectError,
  receiveNotificationClick,
  resetNotificationTarget,
  resolveBootstrapNotification,
} from "../src/state/notificationTarget";
import { createIndexedDbBackend } from "../src/state/offlineCacheIdb";
import {
  flushQuestionDrafts,
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";
import { bumpHubEpoch, currentHubEpoch, setBridge } from "../src/state/rpc";
import { reconcileRestoredTimelines } from "../src/state/sessionIndex";
import { reorderPinned } from "../src/state/sessionOps";
import { dismissToast, ingest, loadingBuffers, useMesh } from "../src/state/store";
import {
  clearWatchedStreamSession,
  isSessionStreamWatched,
  setStreamUnwatched,
} from "../src/state/streamWatch";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { applyTimelineBatch, forgetTimelines } from "../src/state/timelineCache";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import {
  deferred,
  flushMicrotasks,
  resetMeshState,
  testApprovalEvent,
  testEnvelope,
  testQuestionResolvedEvent,
  testSession,
  testTurnFinished,
} from "./fixtures/domain";

const env = (seq: number, sid: string, event: Event) => testEnvelope(seq, sid, event, seq * 1000);

describe("Fix-R2-E 状态层 P0/P1/P2 与热路径回归", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    resetPersistedDraftsForTest();
    resetQuestionDraftsForTest();
    clearWatchedStreamSession();
    forgetTimelines();
    resetNotificationTarget();
    resetMeshState();
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    resetPersistedDraftsForTest();
    resetQuestionDraftsForTest();
    clearWatchedStreamSession();
    forgetTimelines();
    resetNotificationTarget();
    loadingBuffers.clear();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("P0-1: focusSync 用单调 pushSeq 根治 ABA 失败回滚锁死，失焦重入不绕过确认屏障且标旧清 loadingMore", async () => {
    const s1 = testSession({ id: "s1", title: "A" });
    const s2 = testSession({ id: "s2", title: "B" });
    const gates: Array<ReturnType<typeof deferred<Reply>>> = [];
    const { bridge } = createTestBridge({
      capabilities: { nativeBackgroundNotify: false },
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "set_focus") {
          const g = deferred<Reply>();
          gates.push(g);
          return g.promise;
        }
        return { type: "ok" };
      },
    });

    useMesh.setState({
      hubId: "hub-a",
      activeId: "s1",
      mode: "chat",
      narrowView: "chat",
      sessions: [s1, s2],
      timelines: {
        s1: { ...EMPTY_TIMELINE, loaded: true, loadingMore: true },
        s2: { ...EMPTY_TIMELINE, loaded: true, loadingMore: true },
      },
      connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 1 },
    });

    const unbind = bindHubFocusSync(bridge);
    try {
      // 首次 !needsConfirm 失败时同步 setStreamUnwatched
      expect(isSessionStreamWatched("s1")).toBe(true);
      gates[0]!.reject(new Error("initial fail"));
      await flushMicrotasks();
      expect(isSessionStreamWatched("s1")).toBe(false);

      // 切 s2 -> 再切回 s1（进入确认屏障），同时模拟窗口失焦重入 push() 不得绕过确认屏障
      useMesh.setState({ activeId: "s2" });
      useMesh.setState({ activeId: "s1" });
      expect(useMesh.getState().timelines.s1?.loaded).toBe(false);
      expect(useMesh.getState().timelines.s1?.loadingMore).toBe(false);
      expect(isSessionStreamWatched("s1")).toBe(false);

      const blurSpy = vi.spyOn(document, "hasFocus").mockReturnValue(false);
      window.dispatchEvent(new Event("blur"));
      // 失焦重入 push() 后仍未获 Hub 确认，不得提前置 watched=true
      expect(isSessionStreamWatched("s1")).toBe(false);
      blurSpy.mockReturnValue(true);
      window.dispatchEvent(new Event("focus"));

      // ABA：较早发出的 s1 请求失败，绝不能清空最新 s1 请求的确认态
      const earlierS1 = gates[2]!;
      const latestS1 = gates.at(-1)!;
      earlierS1.reject(new Error("stale ABA fail"));
      await flushMicrotasks();
      latestS1.resolve({ type: "ok" });
      await flushMicrotasks();
      expect(isSessionStreamWatched("s1")).toBe(true);
    } finally {
      unbind();
    }
  });

  it("P0-2: timelineCache 废弃全局 seq === prev + 1 假定，精准识别漏正文风险并在 visible 分支先滤旧 seq", () => {
    setStreamUnwatched();
    const base = {
      ...foldEvents(
        [
          env(10, "s1", { type: "user_message", text: "q", images: [] }),
          env(11, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
          env(12, "s1", { type: "text_delta", text: "ans" }),
          env(13, "s1", testTurnFinished("t1", true)),
        ],
        EMPTY_TIMELINE,
      ),
      loaded: true,
      loadingMore: true,
    };

    // 1. 空闲态（open === null）跨全局占号跳号收到控制事件或重复旧 seq，绝不误标旧
    const dupOnly = applyTimelineBatch(
      "s1",
      base,
      [env(12, "s1", { type: "queue_updated", queue: [] })],
      true,
    );
    expect(dupOnly).toBe(base);
    expect(dupOnly.loaded).toBe(true);

    const jumpedIdle = applyTimelineBatch(
      "s1",
      base,
      [env(50, "s1", testQuestionResolvedEvent("q1", { answer: "ok" }))],
      false,
    );
    expect(jumpedIdle.loaded).toBe(true);
    expect(jumpedIdle.lastSeq).toBe(50);

    // 2. 进行中回合（open !== null）未确认态收到纯元事件不误标旧，收到回合内控制事件则标旧并重置 loadingMore
    const openBase = {
      ...foldEvents([env(60, "s1", { type: "turn_started", turn_id: "t2", kind: "chat" })], base),
      loaded: true,
      loadingMore: true,
    };
    const metaSafe = applyTimelineBatch(
      "s1",
      openBase,
      [env(62, "s1", { type: "queue_updated", queue: [] })],
      true,
    );
    expect(metaSafe.loaded).toBe(true);
    const staleOpen = applyTimelineBatch(
      "s1",
      openBase,
      [env(65, "s1", testApprovalEvent("ap-open", "s1"))],
      true,
    );
    expect(staleOpen.loaded).toBe(false);
    expect(staleOpen.loadingMore).toBe(false);

    // 3. ingest 收到未订阅无正文 turn_finished 标旧时同步重置 loadingMore=false
    useMesh.setState({
      hubId: "hub-a",
      activeId: "s1",
      timelines: { s1: openBase },
    });
    ingest([env(70, "s1", testTurnFinished("t2", true))]);
    expect(useMesh.getState().timelines.s1?.loaded).toBe(false);
    expect(useMesh.getState().timelines.s1?.loadingMore).toBe(false);
  });

  it("P1-3: draftPersistence 与 questionDrafts 多窗不复活已删草稿、200ms 防抖与配额折半截断", () => {
    vi.useFakeTimers();
    vi.setSystemTime(10_000);
    // 1. 干净状态下 flushPersistedDrafts 绝不写盘、绝不复活他窗已删草稿
    persistHubDraft("hub-a", "s1", "窗口 A 已落盘");
    expect(loadPersistedHubDraft("hub-a", "s1")).toBe("窗口 A 已落盘");
    window.localStorage.removeItem("meshagent:drafts:v1");
    flushPersistedDrafts();
    expect(window.localStorage.getItem("meshagent:drafts:v1")).toBeNull();

    // 2. 仅新建未上盘的 dirtyWrites 覆盖本地，他窗删除的已落盘键（含 s1 与已被外部清空的旧 s2）不复活
    vi.setSystemTime(10_300);
    persistHubDraft("hub-a", "s1", "旧草稿 1");
    vi.setSystemTime(10_400);
    persistHubDraft("hub-a", "s2", "本地未落盘编辑 2");
    // 模拟另一窗口删掉 s1，同时本窗对 s2 做防抖内改动（s2 尚未落盘过）
    vi.setSystemTime(10_420);
    persistHubDraft("hub-a", "s2", "本地新编辑 2");
    window.localStorage.setItem("meshagent:drafts:v1", JSON.stringify({}));
    flushPersistedDrafts();
    expect(loadPersistedHubDraft("hub-a", "s1")).toBe("");
    expect(loadPersistedHubDraft("hub-a", "s2")).toBe("本地新编辑 2");

    // 3. clearPersistedDraftsForHub 记录 pendingDeletes；单条超配额折半截断保前缀
    clearPersistedDraftsForHub("hub-a");
    expect(loadPersistedHubDraft("hub-a", "s2")).toBe("");

    const origSetItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(function (
      this: Storage,
      key: string,
      val: string,
    ) {
      if (key === "meshagent:drafts:v1" && val.length > 120) {
        throw new DOMException("QuotaExceededError", "QuotaExceededError");
      }
      return origSetItem.call(this, key, val);
    });
    vi.setSystemTime(11_000);
    persistHubDraft("hub-a", "s-big", "A".repeat(400));
    flushPersistedDrafts();
    // 落盘副本被折半截断以保住前缀，但内存中的活草稿保持完整不丢失（V50-021）。
    expect(loadPersistedHubDraft("hub-a", "s-big")).toHaveLength(400);
    const persisted = JSON.parse(window.localStorage.getItem("meshagent:drafts:v1") ?? "{}") as {
      "hub-a"?: { "s-big"?: { text: string } };
    };
    const savedLen = persisted["hub-a"]?.["s-big"]?.text.length ?? 0;
    expect(savedLen).toBeGreaterThan(0);
    expect(savedLen).toBeLessThan(400);
    vi.restoreAllMocks();

    // 4. questionDrafts: 非有限 step 校验、customs 截断、200ms 尾防抖与 pagehide 刷盘
    patchQuestionDraft("hub-a", "s1", "q1", {
      step: Number.NaN,
      customs: { k1: "X".repeat(9_000) },
      singleDraft: "回答草稿",
    });
    expect(getQuestionDraft("hub-a", "s1", "q1").step).toBe(0);
    expect(getQuestionDraft("hub-a", "s1", "q1").customs.k1?.length).toBe(8_000);
    // 防抖期内尚未写盘
    expect(window.localStorage.getItem("meshagent:question_drafts:v1")).toBeNull();
    // pagehide 立即刷盘
    window.dispatchEvent(new Event("pagehide"));
    expect(window.localStorage.getItem("meshagent:question_drafts:v1")).not.toBeNull();
    flushQuestionDrafts();
  });

  it("P1-4 & P1-7: flushCatchup 保持水位防护不放行迟到历史完成；断连清 catchupPending 且瞬态错误保留通知目标", async () => {
    const batcher = createAlertBatcher();
    batcher.onConnected("hub-a", 100, true);
    const apAlert = {
      title: "s1",
      kind: "approval" as const,
      error: null,
      away: true,
      target: { hubId: "hub-a", sessionId: "s1", kind: "approval" as const, requestId: "ap-1" },
    };
    const doneAlert = {
      title: "s1",
      kind: "done" as const,
      error: null,
      away: true,
      target: { hubId: "hub-a", sessionId: "s1", kind: "done" as const, turnId: "t-old" },
    };
    expect(
      batcher.processBatch("hub-a", [env(20, "s1", testApprovalEvent("ap-1", "s1"))], [apAlert]),
    ).toEqual([]);
    // 静默超时仅刷出未决审批，但 catchupUntil=100 仍在，后续 seq=50 的历史完成仍被抑制
    expect(batcher.flushCatchup("hub-a")).toHaveLength(1);
    expect(
      batcher.processBatch("hub-a", [env(50, "s1", testTurnFinished("t-old", true))], [doneAlert]),
    ).toEqual([]);
    // 真正越过 100 进入实时态后正常放行
    const liveDone = {
      ...doneAlert,
      target: { hubId: "hub-a", sessionId: "s1", kind: "done" as const, turnId: "t-live" },
    };
    expect(
      batcher.processBatch("hub-a", [env(101, "s1", testTurnFinished("t-live", true))], [liveDone]),
    ).toHaveLength(1);

    // 永久错误 vs 瞬态错误判定
    expect(isPermanentConnectError("unauthorized")).toBe(true);
    expect(isPermanentConnectError("transport")).toBe(false);
    expect(isPermanentConnectError("timeout")).toBe(false);

    // connection.ts 在 disconnected(transport) 时清 catchupPending 但保留通知定位目标，在 unauthorized 时清除
    const hub = testHub("hub-a", "Hub A");
    const s1 = testSession({ id: "s1", title: "目标会话" });
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [hub],
      getHubState: async () => testConnectedState("hub-a", "Hub A", { latestSeq: 10 }),
      invoke: async (_h, cmd) => defaultHubReply(cmd, { name: "Hub A", sessions: [s1] }),
    });
    stopConn = startConnection(bridge);
    await Promise.resolve();
    await Promise.resolve();
    resolveBootstrapNotification(null, async () => undefined, currentHubEpoch);
    useMesh.setState({ hubs: [hub], hubId: "hub-a", sessions: [] });
    receiveNotificationClick(
      { hubId: "hub-a", sessionId: "s1", kind: "done", turnId: "t1" },
      async () => undefined,
      currentHubEpoch,
    );
    emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "disconnected", reason: { code: "transport", detail: "lost" } },
    });
    // 瞬态断连重连后仍可定位目标会话
    useMesh.setState({ sessions: [s1] });
    emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 12 }),
    });
    await vi.waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));
  });

  it("P1-5: offlineCacheIdb 覆盖 onclose 自愈、UnknownError 不删库、NotFoundError 损坏重建与 clearAll 串行防 onblocked", async () => {
    let openCount = 0;
    let deleteCount = 0;
    let activeDb: {
      onclose: (() => void) | null;
      onversionchange: (() => void) | null;
      objectStoreNames: { contains: (name: string) => boolean };
      close: ReturnType<typeof vi.fn>;
      transaction: ReturnType<typeof vi.fn>;
    } | null = null;
    let openBehavior: "ok" | "unknown" | "notfound_once" | "invalid_state" = "unknown";
    const deleteGate = deferred<void>();
    let gateDelete = false;

    const fakeFactory = {
      open: vi.fn(() => {
        openCount += 1;
        const req: Record<string, unknown> = {};
        queueMicrotask(() => {
          if (openBehavior === "unknown") {
            req.error = Object.assign(new Error("transient"), { name: "UnknownError" });
            (req.onerror as (() => void) | undefined)?.();
            return;
          }
          if (openBehavior === "notfound_once") {
            openBehavior = "ok";
            req.error = Object.assign(new Error("missing"), { name: "NotFoundError" });
            (req.onerror as (() => void) | undefined)?.();
            return;
          }
          if (openBehavior === "invalid_state") {
            req.error = Object.assign(new Error("private"), { name: "InvalidStateError" });
            (req.onerror as (() => void) | undefined)?.();
            return;
          }
          activeDb = {
            onclose: null,
            onversionchange: null,
            objectStoreNames: { contains: () => true },
            close: vi.fn(),
            transaction: vi.fn(() => ({
              objectStore: () => ({
                get: () => {
                  const r: Record<string, unknown> = {};
                  queueMicrotask(() => {
                    r.result = undefined;
                    (r.onsuccess as (() => void) | undefined)?.();
                  });
                  return r;
                },
              }),
            })),
          };
          req.result = activeDb;
          (req.onsuccess as (() => void) | undefined)?.();
        });
        return req as unknown as IDBOpenDBRequest;
      }),
      deleteDatabase: vi.fn(() => {
        deleteCount += 1;
        const req: Record<string, unknown> = {};
        if (gateDelete) {
          void deleteGate.promise.then(() => (req.onsuccess as (() => void) | undefined)?.());
        } else {
          queueMicrotask(() => (req.onsuccess as (() => void) | undefined)?.());
        }
        return req as unknown as IDBOpenDBRequest;
      }),
    } as unknown as IDBFactory;

    const idb = createIndexedDbBackend(fakeFactory, "test-db", 1);

    // 1. UnknownError 归瞬态：不删库、不永久禁用
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(deleteCount).toBe(0);
    expect(openCount).toBe(1);

    // 2. NotFoundError 归损坏：删库重建一次后成功打开
    openBehavior = "notfound_once";
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(deleteCount).toBe(1);
    expect(openCount).toBe(3);

    // 3. WKWebView db.onclose 触发后下次访问自动重开
    activeDb!.onclose?.();
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(openCount).toBe(4);

    // 4. clearAll 独立串行锁：清理在途并发 readShell 等待删库完成后再续开（不竞态触发 onblocked，不静默丢操作）
    gateDelete = true;
    const clearTask = idb.clearAll();
    const concurrentRead = idb.readShell("hub-a");
    await flushMicrotasks();
    expect(openCount).toBe(4);
    deleteGate.resolve();
    await clearTask;
    expect(await concurrentRead).toBeNull();
    expect(openCount).toBe(5);

    // 5. 开库阶段 InvalidStateError 归永久禁用且不删库
    const beforeDel = deleteCount;
    openBehavior = "invalid_state";
    await idb.clearAll();
    gateDelete = false;
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(deleteCount).toBe(beforeDel + 1);
    expect(openCount).toBe(6);
  });

  it("P2 & 热路径: reorderPinned 跨代际不弹错、collabTurnEvents 32 键 LRU 与 droppedIds 清理、无变更引用保持", async () => {
    // 1. reorderPinned 切 Hub 后旧失败不弹 Toast
    const gate = deferred<Reply>();
    const { bridge } = createTestBridge({
      invoke: async () => gate.promise,
    });
    setBridge(bridge);
    const s1 = testSession({ id: "s1", pinned_at: 200 });
    const s2 = testSession({ id: "s2", pinned_at: 100 });
    useMesh.setState({
      hubId: "hub-a",
      hubs: [testHub("hub-a", "Hub A")],
      hubName: "Hub A",
      sessions: [s1, s2],
      connection: testConnectedState("hub-a", "Hub A"),
    });
    const reorderTask = reorderPinned(["s2", "s1"]);
    bumpHubEpoch();
    gate.reject({ code: "workspace", detail: "old hub err" });
    await reorderTask;
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 2. applyHubName 与 dismissToast 无变更保持原引用
    const beforeHubs = useMesh.getState().hubs;
    applyHubName("hub-a", "Hub A");
    expect(useMesh.getState().hubs).toBe(beforeHubs);
    const beforeToasts = useMesh.getState().toasts;
    dismissToast(999_999);
    expect(useMesh.getState().toasts).toBe(beforeToasts);

    // 3. collabTurnEvents 32 键 LRU 上限与 reconcileRestoredTimelines 清理 droppedIds
    const { bridge: collabBridge } = createTestBridge({
      invoke: async (_h, cmd) =>
        cmd.type === "get_collab_turn_events"
          ? { type: "collab_turn_events", events: [], has_more: false }
          : { type: "ok" },
    });
    setBridge(collabBridge);
    useMesh.setState({
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A"),
      collabTurnEvents: {},
    });
    for (let i = 1; i <= 35; i += 1) {
      await loadCollabTurnEvents("p1", `c${i}`, `t${i}`);
    }
    const keys = Object.keys(useMesh.getState().collabTurnEvents);
    expect(keys).toHaveLength(32);
    expect(keys).not.toContain(collabTurnKey("hub-a", "p1", "c1", "t1"));
    expect(keys).toContain(collabTurnKey("hub-a", "p1", "c35", "t35"));

    const reconciled = reconcileRestoredTimelines(
      [],
      ["c35"],
      {},
      {},
      {},
      useMesh.getState().collabTurnEvents,
      {},
      {},
    );
    expect(reconciled.collabTurnEvents[collabTurnKey("hub-a", "p1", "c35", "t35")]).toBeUndefined();
  });
});
