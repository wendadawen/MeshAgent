import { afterEach, describe, expect, it, vi } from "vitest";
import {
  CACHE_SCHEMA_VERSION,
  compactTimelineForCache,
  isValidShellSnapshot,
  isValidTimelineSnapshot,
  timelineKey,
  type TimelineSnapshot,
  type TimelineSnapshotMeta,
} from "../src/state/offlineCacheCodec";
import {
  clearHubOfflineCache,
  flushOfflineCacheWrites,
  scheduleTimelineCacheWrite,
  setOfflineCacheBackend,
  writeShellCacheNow,
  writeTimelineCacheNow,
} from "../src/state/offlineCache";
import { createIndexedDbBackend, type OfflineCacheBackend } from "../src/state/offlineCacheIdb";
import type { Session, Timeline } from "../src/state/types";

const makeDeferred = <T = void>() => {
  let resolve!: (v: T | PromiseLike<T>) => void;
  let reject!: (err?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
};

const baseUsage = {
  input_tokens: 0,
  output_tokens: 0,
  total_tokens: 0,
  cache_read_tokens: 0,
  cache_creation_tokens: 0,
};

const makeTimeline = (text = "hello"): Timeline => ({
  entries: [{ kind: "user", key: "u1", ts: 1, text, images: [] }],
  open: null,
  firstSeq: 1,
  lastSeq: 1,
  loaded: true,
  hasMore: false,
  loadingMore: false,
  loadEarlierFailed: false,
  lastUser: { text, images: [] },
  userPending: false,
  context: null,
  contextHistory: [],
  contextPeak: 0,
  contextCompactions: 0,
  turnCount: 0,
  totalUsage: { ...baseUsage },
  hasUsage: false,
  statsSeq: 0,
  statsAuthoritative: false,
});

const makeSession = (overrides: Partial<Session> = {}): Session => ({
  id: "s1",
  title: "T",
  provider: "mock",
  model: "m",
  effort: null,
  fast: false,
  thinking: false,
  context_tier: null,
  cwd: "/w",
  permission: "ask",
  status: "idle",
  external_id: null,
  parent_id: null,
  archived: false,
  unread: false,
  pinned_at: null,
  context_used: null,
  context_limit: 0,
  process_alive: false,
  created_at: 1,
  updated_at: 1,
  ...overrides,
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

afterEach(() => {
  setOfflineCacheBackend(null);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("offlineCacheIdb hardening", () => {
  it("V50-251: globalThis.indexedDB getter 抛 SecurityError 时静默降级为 NOOP", async () => {
    const original = Object.getOwnPropertyDescriptor(globalThis, "indexedDB");
    Object.defineProperty(globalThis, "indexedDB", {
      configurable: true,
      get() {
        throw Object.assign(new Error("blocked"), { name: "SecurityError" });
      },
    });
    try {
      const backend = createIndexedDbBackend();
      expect(await backend.readShell("h1")).toBeNull();
      expect(await backend.listTimelineMeta()).toEqual([]);
      await expect(backend.clearAll()).resolves.toBeUndefined();
    } finally {
      if (original) Object.defineProperty(globalThis, "indexedDB", original);
    }
  });

  it("V50-761 & V50-252: open() 挂起超过超时时间后拒绝并降级不死锁", async () => {
    vi.useFakeTimers();
    const fakeFactory = {
      open: vi.fn(() => ({}) as IDBOpenDBRequest),
      deleteDatabase: vi.fn(() => ({}) as IDBOpenDBRequest),
    } as unknown as IDBFactory;

    const backend = createIndexedDbBackend(fakeFactory, "hang-db", 2, 100);
    const readPromise = backend.readShell("h1");
    await vi.advanceTimersByTimeAsync(120);
    expect(await readPromise).toBeNull();
    const clearPromise = backend.clearAll();
    await vi.advanceTimersByTimeAsync(120);
    await expect(clearPromise).resolves.toBeUndefined();
  });

  it("V50-890: onupgradeneeded 同步抛错时立即 reject 不挂起", async () => {
    const fakeFactory = {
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

    const backend = createIndexedDbBackend(fakeFactory, "upgrade-fail", 2, 1000);
    expect(await backend.readShell("h1")).toBeNull();
  });

  it("V50-257: 缺少必需索引时触发 NotFoundError 删库重建一次", async () => {
    let openCount = 0;
    let deleteCount = 0;
    const makeDb = (hasIndex: boolean) => ({
      onclose: null,
      onversionchange: null,
      objectStoreNames: { contains: () => true },
      close: vi.fn(),
      transaction: vi.fn(() => ({
        abort: vi.fn(),
        objectStore: () => ({
          indexNames: { contains: (name: string) => hasIndex || name !== "updatedAt" },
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
    });
    const fakeFactory = {
      open: vi.fn(() => {
        openCount += 1;
        const req: Record<string, unknown> = {};
        queueMicrotask(() => {
          req.result = makeDb(openCount >= 2);
          (req.onsuccess as (() => void) | undefined)?.();
        });
        return req as unknown as IDBOpenDBRequest;
      }),
      deleteDatabase: vi.fn(() => {
        deleteCount += 1;
        const req: Record<string, unknown> = {};
        queueMicrotask(() => (req.onsuccess as (() => void) | undefined)?.());
        return req as unknown as IDBOpenDBRequest;
      }),
    } as unknown as IDBFactory;

    const backend = createIndexedDbBackend(fakeFactory, "idx-db", 2);
    expect(await backend.readShell("h1")).toBeNull();
    expect(deleteCount).toBe(1);
    expect(openCount).toBe(2);
  });

  it("V50-889: listTimelineMeta 跳过 null 损坏行并把 NaN updatedAt 归一化为 -Infinity", async () => {
    const fakeFactory = {
      open: vi.fn(() => {
        const req: Record<string, unknown> = {};
        queueMicrotask(() => {
          req.result = {
            onclose: null,
            onversionchange: null,
            objectStoreNames: { contains: () => true },
            close: vi.fn(),
            transaction: vi.fn(() => ({
              abort: vi.fn(),
              objectStore: () => ({
                indexNames: { contains: () => true },
                getAll: () => {
                  const r: Record<string, unknown> = {};
                  queueMicrotask(() => {
                    r.result = [
                      null,
                      { key: "bad-no-hub" },
                      { key: "k1", hubId: "h1", sessionId: "s1", updatedAt: Number.NaN },
                      { key: "k2", hubId: "h1", sessionId: "s2", updatedAt: 42 },
                    ];
                    (r.onsuccess as (() => void) | undefined)?.();
                  });
                  return r;
                },
              }),
            })),
          };
          (req.onsuccess as (() => void) | undefined)?.();
        });
        return req as unknown as IDBOpenDBRequest;
      }),
      deleteDatabase: vi.fn(),
    } as unknown as IDBFactory;

    const backend = createIndexedDbBackend(fakeFactory, "meta-db", 2);
    expect(await backend.listTimelineMeta()).toEqual([
      { key: "k1", hubId: "h1", sessionId: "s1", updatedAt: Number.NEGATIVE_INFINITY },
      { key: "k2", hubId: "h1", sessionId: "s2", updatedAt: 42 },
    ]);
  });
});

describe("offlineCache serial queue & race protection", () => {
  it("V50-150 & V50-151: 同 Hub 壳写与时间线写严格串行，慢旧写不覆盖新写", async () => {
    const shellGate = makeDeferred();
    const writtenShells: Array<string | null> = [];
    const tlGate = makeDeferred();
    const writtenTimelines: string[] = [];

    const mockBackend: OfflineCacheBackend = {
      readShell: async () => null,
      writeShell: async (snap) => {
        if (snap.lastActiveId === "old") await shellGate.promise;
        writtenShells.push(snap.lastActiveId);
      },
      readTimeline: async () => null,
      writeTimeline: async (snap) => {
        const first = snap.timeline.entries[0];
        const text = first?.kind === "user" ? first.text : "";
        if (text === "old") await tlGate.promise;
        writtenTimelines.push(text);
      },
      listTimelineMeta: async () => [],
      deleteTimeline: async () => undefined,
      deleteShell: async () => undefined,
      deleteHub: async () => undefined,
      clearAll: async () => undefined,
    };
    setOfflineCacheBackend(mockBackend);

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
  });

  it("V50-154: compact === null 删除与较早 writeTimeline 串行不复活", async () => {
    const writeGate = makeDeferred();
    const ops: string[] = [];
    setOfflineCacheBackend({
      readShell: async () => null,
      writeShell: async () => undefined,
      readTimeline: async () => null,
      writeTimeline: async () => {
        await writeGate.promise;
        ops.push("write");
      },
      listTimelineMeta: async () => [],
      deleteTimeline: async () => {
        ops.push("delete");
      },
      deleteShell: async () => undefined,
      deleteHub: async () => undefined,
      clearAll: async () => undefined,
    });

    const pWrite = writeTimelineCacheNow("h1", "s1", makeTimeline("ok"));
    const hugeTimeline: Timeline = { ...makeTimeline("x"), entries: [] };
    const pDelete = writeTimelineCacheNow("h1", "s1", hugeTimeline);
    writeGate.resolve();
    await Promise.all([pWrite, pDelete]);
    expect(ops).toEqual(["write", "delete"]);
  });

  it("V50-153: clearHubOfflineCache 后发起的新一代写不会被 deleteHub 误删", async () => {
    const oldWriteGate = makeDeferred();
    const ops: string[] = [];
    setOfflineCacheBackend({
      readShell: async () => null,
      writeShell: async (snap) => {
        if (snap.lastActiveId === "old") await oldWriteGate.promise;
        ops.push(`write:${snap.lastActiveId}`);
      },
      readTimeline: async () => null,
      writeTimeline: async () => undefined,
      listTimelineMeta: async () => [],
      deleteTimeline: async () => undefined,
      deleteShell: async () => undefined,
      deleteHub: async () => {
        ops.push("deleteHub");
      },
      clearAll: async () => undefined,
    });

    const oldWrite = writeShellCacheNow("h1", [], "old");
    await Promise.resolve();
    const clearing = clearHubOfflineCache("h1");
    const newWrite = writeShellCacheNow("h1", [], "fresh");
    oldWriteGate.resolve();
    await Promise.all([oldWrite, clearing, newWrite]);
    expect(ops).toEqual(["deleteHub", "write:fresh"]);
  });

  it("V50-152: evictOverflowTimelines 不误删淘汰快照期间被他端刷新的时间线", async () => {
    const listGate = makeDeferred<TimelineSnapshotMeta[]>();
    const deleted: string[] = [];
    const staleList: TimelineSnapshotMeta[] = Array.from({ length: 34 }, (_, i) => ({
      key: timelineKey(i < 20 ? "h2" : "h1", `s${i}`),
      hubId: i < 20 ? "h2" : "h1",
      sessionId: `s${i}`,
      updatedAt: i === 0 ? 1 : 100 + i,
    }));
    setOfflineCacheBackend({
      readShell: async () => null,
      writeShell: async () => undefined,
      readTimeline: async () => null,
      writeTimeline: async () => undefined,
      listTimelineMeta: async () => listGate.promise,
      deleteTimeline: async (k) => {
        deleted.push(k);
      },
      deleteShell: async () => undefined,
      deleteHub: async () => undefined,
      clearAll: async () => undefined,
    });

    const w1 = writeTimelineCacheNow("h1", "s99", makeTimeline("a"));
    await Promise.resolve();
    // 淘汰快照返回前，h2 的 s0 被刷新为最新
    const w2 = writeTimelineCacheNow("h2", "s0", makeTimeline("refreshed"));
    listGate.resolve(staleList);
    await Promise.all([w1, w2]);
    expect(deleted).not.toContain(timelineKey("h2", "s0"));
  });

  it("V50-255: flushOfflineCacheWrites 与防抖回调吞掉后端错误不泄漏 unhandledRejection", async () => {
    setOfflineCacheBackend({
      readShell: async () => null,
      writeShell: async () => {
        throw new Error("QuotaExceededError");
      },
      readTimeline: async () => null,
      writeTimeline: async () => {
        throw new Error("QuotaExceededError");
      },
      listTimelineMeta: async () => [],
      deleteTimeline: async () => undefined,
      deleteShell: async () => undefined,
      deleteHub: async () => undefined,
      clearAll: async () => undefined,
    });

    scheduleTimelineCacheWrite("h1", "s1", makeTimeline("boom"));
    await expect(flushOfflineCacheWrites()).resolves.toBeUndefined();
  });
});

describe("offlineCacheCodec validation & compaction", () => {
  it("V50-168: compactTimelineForCache 截断超长 approval.reason 与 error.detail", () => {
    const huge = "a".repeat(200_000);
    const tl = makeTimeline();
    tl.entries = [
      { kind: "error", key: "e1", ts: 1, error: { code: "unknown", detail: huge } },
      {
        kind: "turn",
        key: "t1",
        ts: 2,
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
        state: "done",
        error: null,
        finishedAt: 3,
        durationMs: 1,
        waitMs: 0,
        provider: "mock",
        model: "m",
        usage: null,
        retry: null,
        compactFrom: null,
        genMs: 0,
        genEstTokens: 0,
        lastStreamAt: null,
        streamSamples: [],
      },
    ];
    const compact = compactTimelineForCache(tl);
    expect(compact).not.toBeNull();
    const err = compact!.entries[0];
    expect(err?.kind === "error" && err.error.detail.length).toBeLessThan(10_000);
    const turn = compact!.entries[1];
    expect(
      turn?.kind === "turn" &&
        turn.parts[0]?.kind === "approval" &&
        (turn.parts[0].reason?.length ?? 0),
    ).toBeLessThan(10_000);
  });

  it("V50-258 & V50-762: 严格校验 shell/timeline 快照字段与 key", () => {
    expect(
      isValidShellSnapshot(
        {
          schemaVersion: CACHE_SCHEMA_VERSION,
          hubId: "h1",
          updatedAt: 1,
          lastActiveId: null,
          sessions: [makeSession({ id: "__proto__" })],
        },
        "h1",
      ),
    ).toBe(false);
    expect(
      isValidShellSnapshot(
        {
          schemaVersion: CACHE_SCHEMA_VERSION,
          hubId: "h1",
          updatedAt: 1,
          lastActiveId: null,
          sessions: [makeSession({ provider: "unknown" as Session["provider"] })],
        },
        "h1",
      ),
    ).toBe(false);

    const wrongKey = { ...makeValidTimelineSnapshot(), key: "wrong" };
    expect(isValidTimelineSnapshot(wrongKey, "h1", "s1")).toBe(false);

    const badOrphan = makeValidTimelineSnapshot("h1", "s1", {
      ...makeTimeline(),
      orphanDecisions: "bad" as unknown as Timeline["orphanDecisions"],
    });
    expect(isValidTimelineSnapshot(badOrphan, "h1", "s1")).toBe(false);

    const badCtx = makeValidTimelineSnapshot("h1", "s1", {
      ...makeTimeline(),
      contextHistory: [{ seq: 1, ts: 1, used: Number.NaN, limit: 100 }],
    });
    expect(isValidTimelineSnapshot(badCtx, "h1", "s1")).toBe(false);

    const badQuestion = makeValidTimelineSnapshot("h1", "s1", {
      ...makeTimeline(),
      entries: [
        {
          kind: "turn",
          key: "t1",
          ts: 1,
          parts: [
            {
              kind: "question",
              id: "q1",
              ts: 1,
              items: [],
              deferred: false,
              answer: null,
              by: "human",
              resolvedAt: null,
              cancelled: false,
            },
          ],
          state: "done",
          error: null,
          finishedAt: 1,
          durationMs: 0,
          waitMs: 0,
          provider: null,
          model: null,
          usage: null,
          retry: null,
          compactFrom: null,
          genMs: 0,
          genEstTokens: 0,
          lastStreamAt: null,
          streamSamples: [],
        },
      ],
    });
    expect(isValidTimelineSnapshot(badQuestion, "h1", "s1")).toBe(false);

    const badTurnError = makeValidTimelineSnapshot("h1", "s1", {
      ...makeTimeline(),
      entries: [
        {
          kind: "turn",
          key: "t1",
          ts: 1,
          parts: [],
          state: "error",
          error: "bad" as unknown as { code: "unknown"; detail: string },
          finishedAt: 1,
          durationMs: 0,
          waitMs: 0,
          provider: null,
          model: 123 as unknown as string,
          usage: null,
          retry: null,
          compactFrom: null,
          genMs: 0,
          genEstTokens: 0,
          lastStreamAt: null,
          streamSamples: [],
        },
      ],
    });
    expect(isValidTimelineSnapshot(badTurnError, "h1", "s1")).toBe(false);
  });
});
