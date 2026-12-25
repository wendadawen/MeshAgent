// R3-E 状态层终审回归测试：切流断线保过滤与退避重试、IDB 独立清库锁与缺表重建、真 LRU、loadEarlier 守卫与 discardCatchup 回退。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Command, Event, Reply } from "../src/protocol";
import { createAlertBatcher } from "../src/state/alertBatch";
import { collabTurnKey } from "../src/state/collabModel";
import { loadCollabTurnEvents, touchCollabTurnKey } from "../src/state/collaboration";
import { bindHubFocusSync } from "../src/state/focusSync";
import { createIndexedDbBackend } from "../src/state/offlineCacheIdb";
import {
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";
import { setBridge } from "../src/state/rpc";
import { loadEarlier } from "../src/state/sessionLoad";
import { useMesh } from "../src/state/store";
import {
  clearWatchedStreamSession,
  isSessionStreamWatched,
  setStreamUnwatched,
} from "../src/state/streamWatch";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { applyTimelineBatch, forgetTimelines } from "../src/state/timelineCache";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";
import {
  deferred,
  flushMicrotasks,
  resetMeshState,
  testApprovalEvent,
  testEnvelope,
  testSession,
  testTurnFinished,
} from "./fixtures/domain";

const env = (seq: number, sid: string, event: Event) => testEnvelope(seq, sid, event, seq * 1000);

describe("R3-E 状态层终审专项回归", () => {
  beforeEach(() => {
    resetQuestionDraftsForTest();
    clearWatchedStreamSession();
    forgetTimelines();
    resetMeshState();
  });

  afterEach(() => {
    resetQuestionDraftsForTest();
    clearWatchedStreamSession();
    forgetTimelines();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("P1-1: 同 Hub 断线保持 filterActive 防重连期误折叠，set_focus 失败有界退避重试恢复，纯元事件不误标旧", async () => {
    vi.useFakeTimers();
    const s1 = testSession({ id: "s1", title: "A" });
    let focusCalls = 0;
    let failCount = 2;
    const { bridge } = createTestBridge({
      capabilities: { nativeBackgroundNotify: false },
      invoke: async (_h, cmd: Command): Promise<Reply> => {
        if (cmd.type === "set_focus") {
          focusCalls += 1;
          if (failCount > 0) {
            failCount -= 1;
            throw new Error("transient focus fail");
          }
        }
        return { type: "ok" };
      },
    });
    useMesh.setState({
      hubId: "hub-a",
      activeId: "s1",
      mode: "chat",
      narrowView: "chat",
      sessions: [s1],
      connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 1 },
    });

    const unbind = bindHubFocusSync(bridge);
    try {
      // 首次失败 -> 退回 unwatched，500ms 后重试第 1 次仍失败，1000ms 后重试第 2 次成功恢复 watched
      await flushMicrotasks();
      expect(isSessionStreamWatched("s1")).toBe(false);
      expect(focusCalls).toBe(1);

      await vi.advanceTimersByTimeAsync(500);
      await flushMicrotasks();
      expect(focusCalls).toBe(2);
      expect(isSessionStreamWatched("s1")).toBe(false);

      await vi.advanceTimersByTimeAsync(1000);
      await flushMicrotasks();
      expect(focusCalls).toBe(3);
      expect(isSessionStreamWatched("s1")).toBe(true);

      // 同 Hub 断线保持 filterActive=true/confirmedWatched=null，不放行未确认折叠
      useMesh.setState({ connection: { state: "reconnecting", attempt: 1 } });
      expect(isSessionStreamWatched("s1")).toBe(false);

      // 切 Hub 时清零订阅态
      useMesh.setState({ hubId: "hub-b" });
      expect(isSessionStreamWatched("s1")).toBe(true);
    } finally {
      unbind();
    }

    // 纯元事件（session_updated / queue_updated / context_updated）在 open !== null 未确认态下不误标旧
    setStreamUnwatched();
    const openTl = {
      ...foldEvents(
        [
          env(1, "s1", { type: "user_message", text: "hi", images: [] }),
          env(2, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
        ],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    const next = applyTimelineBatch(
      "s1",
      openTl,
      [
        env(3, "s1", { type: "session_updated", session: s1 }),
        env(4, "s1", { type: "queue_updated", queue: [] }),
        env(5, "s1", { type: "context_updated", used: 100, limit: 1000 }),
      ],
      true,
    );
    expect(next.loaded).toBe(true);
  });

  it("P1-2 & P2-2: offlineCacheIdb 缺表自愈重建、旧连接 onclose 不击穿新句柄、clearAll 期间写操作不丢失", async () => {
    let openCount = 0;
    let deleteCount = 0;
    let missingMetaOnce = true;
    const dbs: Array<{
      onclose: (() => void) | null;
      onversionchange: (() => void) | null;
      objectStoreNames: { contains: (n: string) => boolean };
      close: ReturnType<typeof vi.fn>;
      transaction: ReturnType<typeof vi.fn>;
    }> = [];
    const writtenShells: string[] = [];
    const deleteGate = deferred<void>();
    let gateDelete = false;

    const fakeFactory = {
      open: vi.fn(() => {
        openCount += 1;
        const req: Record<string, unknown> = {};
        queueMicrotask(() => {
          const dropMeta = missingMetaOnce;
          missingMetaOnce = false;
          const db = {
            onclose: null as (() => void) | null,
            onversionchange: null as (() => void) | null,
            objectStoreNames: {
              contains: (name: string) => (dropMeta ? name !== "timeline_meta" : true),
            },
            close: vi.fn(),
            transaction: vi.fn(() => {
              const tx: Record<string, unknown> = {
                objectStore: () => ({
                  put: (val: { hubId?: string }) => {
                    if (val?.hubId) writtenShells.push(val.hubId);
                    queueMicrotask(() => (tx.oncomplete as (() => void) | undefined)?.());
                  },
                  get: () => {
                    const r: Record<string, unknown> = {};
                    queueMicrotask(() => {
                      r.result = undefined;
                      (r.onsuccess as (() => void) | undefined)?.();
                    });
                    return r;
                  },
                }),
              };
              return tx;
            }),
          };
          dbs.push(db);
          req.result = db;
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

    const idb = createIndexedDbBackend(fakeFactory, "r3-idb", 1);

    // 1. P2-2: 首次 open 缺少 timeline_meta，自动 close + NotFoundError 触发一次删库重建
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(deleteCount).toBe(1);
    expect(openCount).toBe(2);

    // 2. P1-2: clearAll 在途期间发起 writeShell，等待删库完成后自动重开并完整落盘不丢写
    gateDelete = true;
    const clearing = idb.clearAll();
    const writeDuringClear = idb.writeShell({
      schemaVersion: 2,
      hubId: "hub-after-clear",
      sessions: [],
      lastActiveId: null,
      updatedAt: 1,
    });
    await flushMicrotasks();
    expect(openCount).toBe(2); // 删库期间绝不并发 open
    deleteGate.resolve();
    await clearing;
    await writeDuringClear;
    expect(openCount).toBe(3);
    expect(writtenShells).toEqual(["hub-after-clear"]);

    // 3. 旧连接 db[1] 晚到触发 onclose，绝不击穿新连接 db[2] 的 dbPromise
    dbs[1]!.onclose?.();
    await idb.readShell("hub-after-clear");
    expect(openCount).toBe(3);
  });

  it("P1-3 & P1-4: finishTurn 标旧复位 loadingMore、loadEarlier 校验 connected/loaded、collabTurnEvents 真 LRU", async () => {
    // 1. finishTurn 在已加载会话无 open 回合收到正常 turn_finished 时同步重置 loadingMore=false
    const loadedNoOpen = {
      ...foldEvents(
        [env(1, "s1", { type: "user_message", text: "hi", images: [] })],
        EMPTY_TIMELINE,
      ),
      loaded: true,
      loadingMore: true,
    };
    const staled = foldEvents([env(2, "s1", testTurnFinished("t-orphan", true))], loadedNoOpen);
    expect(staled.loaded).toBe(false);
    expect(staled.loadingMore).toBe(false);

    // 2. loadEarlier 断线早退、在途标旧后丢弃过期分页且不误弹错误 Toast
    const pageGate = deferred<Reply>();
    let historyCalls = 0;
    const { bridge } = createTestBridge({
      invoke: async (_h, cmd: Command) => {
        if (cmd.type === "get_session_history") {
          historyCalls += 1;
          return pageGate.promise;
        }
        return { type: "ok" };
      },
    });
    setBridge(bridge);
    const tl = { ...EMPTY_TIMELINE, loaded: true, hasMore: true, firstSeq: 20, lastSeq: 30 };
    useMesh.setState({
      hubId: "hub-a",
      connection: { state: "disconnected", reason: null },
      timelines: { s1: tl },
    });
    await loadEarlier("s1");
    expect(historyCalls).toBe(0);

    useMesh.setState({ connection: testConnectedState("hub-a", "Hub A") });
    const req = loadEarlier("s1");
    expect(historyCalls).toBe(1);
    // 在途期间时间线被标旧且 loadingMore 复位 -> 拒绝失败时不得弹错误 Toast
    useMesh.setState((s) => ({
      timelines: { ...s.timelines, s1: { ...s.timelines.s1!, loaded: false, loadingMore: false } },
    }));
    pageGate.reject({ code: "workspace", detail: "stale page error" });
    await req;
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 3. P1-4: collabTurnEvents 真 LRU（保活最近访问的 c1，优先淘汰更久未访问的 c2）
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
    for (let i = 1; i <= 32; i += 1) {
      await loadCollabTurnEvents("p1", `c${i}`, `t${i}`);
    }
    // 命中并保活最早写入的 c1
    touchCollabTurnKey(collabTurnKey("hub-a", "p1", "c1", "t1"));
    await loadCollabTurnEvents("p1", "c33", "t33");
    const keys = Object.keys(useMesh.getState().collabTurnEvents);
    expect(keys).toHaveLength(32);
    expect(keys).toContain(collabTurnKey("hub-a", "p1", "c1", "t1"));
    expect(keys).not.toContain(collabTurnKey("hub-a", "p1", "c2", "t2"));
  });

  it("P2-3 & P2-4: discardCatchup 默认回退 lastSeenSeq、rollbackSeq=false 保水位；questionDrafts 空库无脏写清定时器", () => {
    vi.useFakeTimers();
    // 1. alertBatch.discardCatchup 默认回退 lastSeenSeq，stream_lagged 传 false 保留水位
    const batcher = createAlertBatcher();
    batcher.onConnected("hub-a", 10, true);
    batcher.onConnected("hub-a", 30, true);
    batcher.processBatch(
      "hub-a",
      [env(20, "s1", testApprovalEvent("ap-1", "s1"))],
      [
        {
          title: "s1",
          kind: "approval",
          error: null,
          away: true,
          target: { hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-1" },
        },
      ],
    );
    batcher.discardCatchup("hub-a"); // 默认 rollbackSeq=true -> lastSeenSeq 回退至 0
    expect(
      batcher.processBatch(
        "hub-a",
        [env(20, "s1", testApprovalEvent("ap-1", "s1"))],
        [
          {
            title: "s1",
            kind: "approval",
            error: null,
            away: true,
            target: { hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-1" },
          },
        ],
      ),
    ).toHaveLength(1);

    // rollbackSeq=false 保留已看到的 seq=20，不重放旧序号
    batcher.onConnected("hub-a", 50, true);
    batcher.processBatch("hub-a", [env(35, "s1", testApprovalEvent("ap-2", "s1"))], []);
    batcher.discardCatchup("hub-a", false);
    expect(
      batcher.processBatch(
        "hub-a",
        [env(35, "s1", testApprovalEvent("ap-2", "s1"))],
        [
          {
            title: "s1",
            kind: "approval",
            error: null,
            away: true,
            target: { hubId: "hub-a", sessionId: "s1", kind: "approval", requestId: "ap-2" },
          },
        ],
      ),
    ).toEqual([]);

    // 2. questionDrafts: 仅待删且外部已清空时同步清定时器与脏态
    patchQuestionDraft("hub-a", "s1", "q1", { singleDraft: "temp" });
    vi.advanceTimersByTime(250);
    patchQuestionDraft("hub-a", "s1", "q1", { singleDraft: "" }); // 仅 pendingDeletes，dirtyWrites 为空
    window.localStorage.clear();
    expect(getQuestionDraft("hub-a", "s1", "q1").singleDraft).toBe("");
    vi.advanceTimersByTime(300);
    expect(window.localStorage.getItem("meshagent:question_drafts:v1")).toBeNull();
  });
});
