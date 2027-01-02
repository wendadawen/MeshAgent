// 离线缓存持久化回归测试：覆盖 offlineCacheIdb 自愈/串行锁、offlineCache 写队列竞态与 offlineCacheCodec 深校验。

import { afterEach, describe, expect, it, vi } from "vitest";
import { hydrateHubOffline } from "../src/state/hubSync";
import {
  clearHubOfflineCache,
  flushOfflineCacheWrites,
  scheduleTimelineCacheWrite,
  setOfflineCacheBackend,
  writeShellCacheNow,
  writeTimelineCacheNow,
} from "../src/state/offlineCache";
import {
  CACHE_SCHEMA_VERSION,
  compactTimelineForCache,
  isValidShellSnapshot,
  isValidTimelineSnapshot,
  timelineKey,
  type TimelineSnapshot,
  type TimelineSnapshotMeta,
} from "../src/state/offlineCacheCodec";
import { createIndexedDbBackend, type OfflineCacheBackend } from "../src/state/offlineCacheIdb";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import type { Session, Timeline, TurnEntry } from "../src/state/types";
import {
  deferred,
  flushMicrotasks,
  testEnvelope,
  testSession,
  testTimeline,
  testTurn,
} from "./fixtures/domain";

import { createMemoryOfflineCacheBackend } from "./fixtures/offlineCacheHarness";

const makeTimeline = (text = "hello"): Timeline => ({
  ...EMPTY_TIMELINE,
  entries: [{ kind: "user", key: "u1", ts: 1, text, images: [] }],
  firstSeq: 1,
  lastSeq: 1,
  loaded: true,
  lastUser: { text, images: [] },
});

const makeValidTimelineSnapshot = (
  hubId = "h1",
  sessionId = "s1",
  timeline: Timeline = makeTimeline(),
): TimelineSnapshot => ({
  schemaVersion: CACHE_SCHEMA_VERSION,
  key: timelineKey(hubId, sessionId),
  hubId,
  sessionId,
  timeline,
  updatedAt: 100,
});

const noopBackend = (overrides: Partial<OfflineCacheBackend> = {}): OfflineCacheBackend => ({
  ...createMemoryOfflineCacheBackend(),
  readShell: async () => null,
  readTimeline: async () => null,
  listTimelineMeta: async () => [],
  ...overrides,
});

interface FakeDbHandle {
  onclose: (() => void) | null;
  onversionchange: (() => void) | null;
  objectStoreNames: { contains: (name: string) => boolean };
  close: ReturnType<typeof vi.fn>;
  transaction: ReturnType<typeof vi.fn>;
}

const makeAsyncReq = (result: unknown) => {
  const r: Record<string, unknown> = {};
  queueMicrotask(() => {
    r.result = result;
    (r.onsuccess as (() => void) | undefined)?.();
  });
  return r;
};

function createFakeIdbDb(opts: {
  hasStore?: (name: string) => boolean;
  hasIndex?: (name: string) => boolean;
  getResult?: unknown;
  getAllResult?: unknown[];
  onPut?: (val: { hubId?: string }) => void;
}): FakeDbHandle {
  return {
    onclose: null,
    onversionchange: null,
    objectStoreNames: { contains: (name: string) => opts.hasStore?.(name) ?? true },
    close: vi.fn(),
    transaction: vi.fn(() => {
      const tx: Record<string, unknown> = {
        abort: vi.fn(),
        objectStore: () => ({
          indexNames: { contains: (name: string) => opts.hasIndex?.(name) ?? true },
          get: () => makeAsyncReq(opts.getResult),
          getAll: () => makeAsyncReq(opts.getAllResult ?? []),
          put: (val: { hubId?: string }) => {
            opts.onPut?.(val);
            queueMicrotask(() => (tx.oncomplete as (() => void) | undefined)?.());
          },
        }),
      };
      return tx;
    }),
  };
}

afterEach(() => {
  setOfflineCacheBackend(null);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("offlineCacheIdb 降级、重建与串行锁回归", () => {
  it("打开时临时阻塞不删库，下一次读取会重试", async () => {
    const stored = {
      hubId: "hub-a",
      sessions: [],
      lastActiveId: null,
      schemaVersion: CACHE_SCHEMA_VERSION,
      updatedAt: 1,
    };
    const db = createFakeIdbDb({ getResult: stored });
    const open = vi.fn(() => {
      const req: Record<string, unknown> = { result: db };
      const event = open.mock.calls.length === 1 ? "onblocked" : "onsuccess";
      queueMicrotask(() => (req[event] as (() => void) | undefined)?.());
      return req;
    });
    const deleteDatabase = vi.fn();
    const backend = createIndexedDbBackend(
      { open, deleteDatabase } as unknown as IDBFactory,
      "blocked",
      2,
    );
    expect(await backend.readShell("hub-a")).toBeNull();
    expect(open).toHaveBeenCalledTimes(1);
    expect(db.transaction).not.toHaveBeenCalled();
    expect(await backend.readShell("hub-a")).toEqual(stored);
    expect(open).toHaveBeenCalledTimes(2);
    expect(deleteDatabase).not.toHaveBeenCalled();
  });

  it("indexedDB getter 抛 SecurityError 静默降级，open() 超时与 onupgradeneeded 同步抛错不挂起", async () => {
    const original = Object.getOwnPropertyDescriptor(globalThis, "indexedDB");
    Object.defineProperty(globalThis, "indexedDB", {
      configurable: true,
      get() {
        throw Object.assign(new Error("blocked"), { name: "SecurityError" });
      },
    });
    try {
      const noop = createIndexedDbBackend();
      expect(await noop.readShell("h1")).toBeNull();
      expect(await noop.listTimelineMeta()).toEqual([]);
      await expect(noop.clearAll()).resolves.toBeUndefined();
    } finally {
      if (original) Object.defineProperty(globalThis, "indexedDB", original);
    }

    vi.useFakeTimers();
    const hangFactory = {
      open: vi.fn(() => ({}) as IDBOpenDBRequest),
      deleteDatabase: vi.fn(() => ({}) as IDBOpenDBRequest),
    } as unknown as IDBFactory;
    const hangBackend = createIndexedDbBackend(hangFactory, "hang-db", 2, 100);
    const readP = hangBackend.readShell("h1");
    await vi.advanceTimersByTimeAsync(120);
    expect(await readP).toBeNull();
    const clearP = hangBackend.clearAll();
    await vi.advanceTimersByTimeAsync(120);
    await expect(clearP).resolves.toBeUndefined();
    vi.useRealTimers();

    const upgradeFailFactory = {
      open: vi.fn(() => {
        const req: Record<string, unknown> = {
          result: {
            objectStoreNames: [],
            deleteObjectStore: () => undefined,
            createObjectStore: () => {
              throw Object.assign(new Error("upgrade failed"), { name: "AbortError" });
            },
          },
          transaction: { abort: vi.fn() },
        };
        queueMicrotask(() => (req.onupgradeneeded as (() => void) | undefined)?.());
        return req as unknown as IDBOpenDBRequest;
      }),
      deleteDatabase: vi.fn(),
    } as unknown as IDBFactory;
    expect(
      await createIndexedDbBackend(upgradeFailFactory, "upgrade-fail", 2, 1000).readShell("h1"),
    ).toBeNull();
  });

  it("缺少必需索引或表触发 NotFoundError 删库重建一次，listTimelineMeta 清洗损坏行与 NaN updatedAt", async () => {
    const simpleFactory = (
      makeDb: (openIdx: number) => FakeDbHandle,
      onDelete?: () => void,
    ): IDBFactory => {
      let opens = 0;
      return {
        open: vi.fn(() => {
          opens += 1;
          const idx = opens;
          const req: Record<string, unknown> = {};
          queueMicrotask(() => {
            req.result = makeDb(idx);
            (req.onsuccess as (() => void) | undefined)?.();
          });
          return req as unknown as IDBOpenDBRequest;
        }),
        deleteDatabase: vi.fn(() => {
          onDelete?.();
          const req: Record<string, unknown> = {};
          queueMicrotask(() => (req.onsuccess as (() => void) | undefined)?.());
          return req as unknown as IDBOpenDBRequest;
        }),
      } as unknown as IDBFactory;
    };

    for (const mode of ["missing_index", "missing_store"] as const) {
      let openCount = 0;
      let deleteCount = 0;
      const factory = simpleFactory(
        (idx) => {
          openCount = idx;
          return createFakeIdbDb({
            hasIndex: (n) => idx >= 2 || mode !== "missing_index" || n !== "updatedAt",
            hasStore: (n) => idx >= 2 || mode !== "missing_store" || n !== "timeline_meta",
          });
        },
        () => {
          deleteCount += 1;
        },
      );
      expect(await createIndexedDbBackend(factory, `db-${mode}`, 2).readShell("h1")).toBeNull();
      expect([deleteCount, openCount]).toEqual([1, 2]);
    }

    const metaFactory = simpleFactory(() =>
      createFakeIdbDb({
        getAllResult: [
          null,
          { key: "bad-no-hub" },
          { key: "k1", hubId: "h1", sessionId: "s1", updatedAt: Number.NaN },
          { key: "k2", hubId: "h1", sessionId: "s2", updatedAt: 42 },
        ],
      }),
    );
    expect(await createIndexedDbBackend(metaFactory, "meta-db", 2).listTimelineMeta()).toEqual([
      { key: "k1", hubId: "h1", sessionId: "s1", updatedAt: Number.NEGATIVE_INFINITY },
      { key: "k2", hubId: "h1", sessionId: "s2", updatedAt: 42 },
    ]);
  });

  it("UnknownError 不删库、NotFoundError 删库重建、onclose 自愈且旧句柄不击穿新连接、clearAll 串行不丢写、InvalidStateError 永久禁用", async () => {
    let openCount = 0;
    let deleteCount = 0;
    let openMode: "ok" | "unknown" | "notfound_once" | "invalid_state" = "unknown";
    let gateDelete = false;
    const deleteGate = deferred<void>();
    const dbs: FakeDbHandle[] = [];
    const writtenShells: string[] = [];

    const factory = {
      open: vi.fn(() => {
        openCount += 1;
        const req: Record<string, unknown> = {};
        queueMicrotask(() => {
          if (openMode === "unknown") {
            req.error = Object.assign(new Error("transient"), { name: "UnknownError" });
            (req.onerror as (() => void) | undefined)?.();
            return;
          }
          if (openMode === "notfound_once") {
            openMode = "ok";
            req.error = Object.assign(new Error("missing"), { name: "NotFoundError" });
            (req.onerror as (() => void) | undefined)?.();
            return;
          }
          if (openMode === "invalid_state") {
            req.error = Object.assign(new Error("private"), { name: "InvalidStateError" });
            (req.onerror as (() => void) | undefined)?.();
            return;
          }
          const db = createFakeIdbDb({
            onPut: (val) => {
              if (val.hubId) writtenShells.push(val.hubId);
            },
          });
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

    const idb = createIndexedDbBackend(factory, "lifecycle-db", 1);

    // 1. UnknownError 瞬态不删库、不永久禁用
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(deleteCount).toBe(0);
    expect(openCount).toBe(1);

    // 2. NotFoundError 损坏删库重建一次
    openMode = "notfound_once";
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(deleteCount).toBe(1);
    expect(openCount).toBe(3);

    // 3. 当前句柄 onclose 触发后下次访问自动重开
    dbs[0]!.onclose?.();
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(openCount).toBe(4);

    // 4. clearAll 独立串行锁：删库在途并发 writeShell 等待删库完成后重开落盘，旧句柄 onclose 不击穿新连接
    gateDelete = true;
    const clearTask = idb.clearAll();
    const writeDuringClear = idb.writeShell({
      schemaVersion: CACHE_SCHEMA_VERSION,
      hubId: "hub-after-clear",
      sessions: [],
      lastActiveId: null,
      updatedAt: 1,
    });
    await flushMicrotasks();
    expect(openCount).toBe(4);
    deleteGate.resolve();
    await clearTask;
    await writeDuringClear;
    expect(openCount).toBe(5);
    expect(writtenShells).toEqual(["hub-after-clear"]);

    dbs[1]!.onclose?.();
    await idb.readShell("hub-after-clear");
    expect(openCount).toBe(5);

    // 5. 开库阶段 InvalidStateError 永久禁用且不重复开库
    const beforeDel = deleteCount;
    gateDelete = false;
    openMode = "invalid_state";
    await idb.clearAll();
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(await idb.readShell("hub-a")).toBeNull();
    expect(deleteCount).toBe(beforeDel + 1);
    expect(openCount).toBe(6);
  });
});

describe("offlineCache 串行写队列与竞态保护", () => {
  it("同 Hub 壳写、时间线写及 compact===null 删除严格串行，慢旧写不覆盖新写", async () => {
    const shellGate = deferred<void>();
    const writtenShells: Array<string | null> = [];
    const tlGate = deferred<void>();
    const writtenTimelines: string[] = [];
    setOfflineCacheBackend(
      noopBackend({
        writeShell: async (snap) => {
          if (snap.lastActiveId === "old") await shellGate.promise;
          writtenShells.push(snap.lastActiveId);
        },
        writeTimeline: async (snap) => {
          const first = snap.timeline.entries[0];
          const text = first?.kind === "user" ? first.text : "";
          if (text === "old") await tlGate.promise;
          writtenTimelines.push(text);
        },
      }),
    );

    const p1 = writeShellCacheNow("h1", [], "old");
    const p2 = writeShellCacheNow("h1", [], "new");
    shellGate.resolve();
    await Promise.all([p1, p2]);
    expect(writtenShells).toEqual(["old", "new"]);

    const t1 = writeTimelineCacheNow("h1", "s1", makeTimeline("old"));
    const t2 = writeTimelineCacheNow("h1", "s1", makeTimeline("new"));
    tlGate.resolve();
    await Promise.all([t1, t2]);
    expect(writtenTimelines).toEqual(["old", "new"]);

    // compact === null 触发删除与较早 writeTimeline 串行不复活
    const writeGate = deferred<void>();
    const ops: string[] = [];
    setOfflineCacheBackend(
      noopBackend({
        writeTimeline: async () => {
          await writeGate.promise;
          ops.push("write");
        },
        deleteTimeline: async () => {
          ops.push("delete");
        },
      }),
    );
    const pWrite = writeTimelineCacheNow("h1", "s1", makeTimeline("ok"));
    const pDelete = writeTimelineCacheNow("h1", "s1", { ...makeTimeline("x"), entries: [] });
    writeGate.resolve();
    await Promise.all([pWrite, pDelete]);
    expect(ops).toEqual(["write", "delete"]);
  });

  it("clearHubOfflineCache 不误删新一代写、溢出淘汰不误删刷新项、flush 与空缓存水合安全无异常", async () => {
    const oldWriteGate = deferred<void>();
    const ops: string[] = [];
    setOfflineCacheBackend(
      noopBackend({
        writeShell: async (snap) => {
          if (snap.lastActiveId === "old") await oldWriteGate.promise;
          ops.push(`write:${snap.lastActiveId}`);
        },
        deleteHub: async () => {
          ops.push("deleteHub");
        },
      }),
    );
    const oldWrite = writeShellCacheNow("h1", [], "old");
    await Promise.resolve();
    const clearing = clearHubOfflineCache("h1");
    const newWrite = writeShellCacheNow("h1", [], "fresh");
    oldWriteGate.resolve();
    await Promise.all([oldWrite, clearing, newWrite]);
    expect(ops).toEqual(["deleteHub", "write:fresh"]);

    // evictOverflowTimelines 不误删淘汰快照期间被刷新的时间线
    const listGate = deferred<TimelineSnapshotMeta[]>();
    const deleted: string[] = [];
    const staleList: TimelineSnapshotMeta[] = Array.from({ length: 34 }, (_, i) => ({
      key: timelineKey(i < 20 ? "h2" : "h1", `s${i}`),
      hubId: i < 20 ? "h2" : "h1",
      sessionId: `s${i}`,
      updatedAt: i === 0 ? 1 : 100 + i,
    }));
    setOfflineCacheBackend(
      noopBackend({
        listTimelineMeta: async () => listGate.promise,
        deleteTimeline: async (k) => {
          deleted.push(k);
        },
      }),
    );
    const w1 = writeTimelineCacheNow("h1", "s99", makeTimeline("a"));
    await Promise.resolve();
    const w2 = writeTimelineCacheNow("h2", "s0", makeTimeline("refreshed"));
    listGate.resolve(staleList);
    await Promise.all([w1, w2]);
    expect(deleted).not.toContain(timelineKey("h2", "s0"));

    // 后端异常吞错不泄漏 unhandledRejection，空缓存水合安全
    setOfflineCacheBackend(
      noopBackend({
        writeShell: async () => {
          throw new Error("QuotaExceededError");
        },
        writeTimeline: async () => {
          throw new Error("QuotaExceededError");
        },
      }),
    );
    scheduleTimelineCacheWrite("h1", "s1", makeTimeline("boom"));
    await expect(flushOfflineCacheWrites()).resolves.toBeUndefined();
    await expect(hydrateHubOffline("h1", 1)).resolves.toBeUndefined();
  });
});

describe("offlineCacheCodec 压缩截断与深校验", () => {
  it("截断超长 approval.reason / error.detail 且在 8191 边界保持 Emoji 代理对完整", () => {
    const huge = "a".repeat(200_000);
    const tl: Timeline = {
      ...makeTimeline(),
      entries: [
        { kind: "error", key: "e1", ts: 1, error: { code: "unknown", detail: huge } },
        testTurn({
          key: "t1",
          ts: 2,
          state: "done",
          finishedAt: 3,
          durationMs: 1,
          parts: [
            {
              kind: "approval",
              id: "a1",
              ts: 2,
              tool: "sh",
              command: "ls",
              reason: huge,
              decision: "allow",
              by: "human",
              resolvedAt: 3,
              cancelled: false,
            },
          ],
        }),
      ],
    };
    const compact = compactTimelineForCache(tl);
    const err = compact?.entries[0];
    expect(err?.kind === "error" && err.error.detail.length).toBeLessThan(10_000);
    const turn = compact?.entries[1];
    expect(
      turn?.kind === "turn" &&
        turn.parts[0]?.kind === "approval" &&
        (turn.parts[0].reason?.length ?? 0),
    ).toBeLessThan(10_000);

    const boundaryText = `${"x".repeat(8191)}😀tail`;
    const emojiTl = {
      ...foldEvents(
        [testEnvelope(1, "s1", { type: "user_message", text: boundaryText, images: [] })],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    const compactedEmoji = compactTimelineForCache(emojiTl);
    const user = compactedEmoji?.entries[0];
    expect(user?.kind).toBe("user");
    if (user?.kind === "user") {
      const beforeEllipsis = user.text.charCodeAt(user.text.length - 2);
      expect(beforeEllipsis < 0xd800 || beforeEllipsis > 0xdbff).toBe(true);
    }
  });

  it("严格校验 shell 与 timeline 快照的原型键、provider、key、parts、question 与 NaN 字段", () => {
    const isValidTl = (tl: Timeline) =>
      isValidTimelineSnapshot(makeValidTimelineSnapshot("h1", "s1", tl), "h1", "s1");

    const badShells = [
      { sessions: [testSession({ id: "__proto__" })], lastActiveId: null, updatedAt: 1 },
      {
        sessions: [testSession({ provider: "unknown" as Session["provider"] })],
        lastActiveId: null,
        updatedAt: 1,
      },
      { sessions: [null, { bad: true }], lastActiveId: null, updatedAt: 1 },
      { sessions: [], lastActiveId: 123, updatedAt: 1 },
      { sessions: [], lastActiveId: null, updatedAt: Number.NaN },
    ];
    for (const s of badShells) {
      expect(
        isValidShellSnapshot({ schemaVersion: CACHE_SCHEMA_VERSION, hubId: "h1", ...s }, "h1"),
      ).toBe(false);
    }

    expect(
      isValidTimelineSnapshot({ ...makeValidTimelineSnapshot(), key: "wrong" }, "h1", "s1"),
    ).toBe(false);
    const doneTurn = (patch: Partial<TurnEntry>) =>
      testTimeline([testTurn({ key: "t1", state: "done", parts: [], ...patch })]);
    const badQuestion = {
      kind: "question" as const,
      id: "q1",
      ts: 1,
      items: [],
      deferred: false,
      answer: null,
      by: "human" as const,
      resolvedAt: null,
      cancelled: false,
    };
    const badTimelines: Timeline[] = [
      { ...makeTimeline(), orphanDecisions: "bad" as unknown as Timeline["orphanDecisions"] },
      { ...makeTimeline(), contextHistory: [{ seq: 1, ts: 1, used: Number.NaN, limit: 100 }] },
      doneTurn({ parts: [badQuestion] }),
      doneTurn({
        state: "error",
        error: "bad" as unknown as { code: "unknown"; detail: string },
        model: 123 as unknown as string,
      }),
      doneTurn({ parts: "broken" as unknown as [] }),
      doneTurn({ streamSamples: [{ ts: Number.NaN, tokens: 1 }] }),
    ];
    for (const tl of badTimelines) {
      expect(isValidTl(tl)).toBe(false);
    }
  });
});
