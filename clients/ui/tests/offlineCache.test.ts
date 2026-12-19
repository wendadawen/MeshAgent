// Phase 4-C3 单测（缓存篇）：IndexedDB 分层离线缓存、LRU 淘汰、损坏自愈与冷启水合保护。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubEntry } from "../src/bridge/interface";
import { makeSession } from "../src/bridge/mockData";
import type { Command, EventEnvelope, Reply, Session } from "../src/protocol";
import { removeHub, startConnection } from "../src/state/connection";
import { hydrateHubOffline } from "../src/state/hubSync";
import {
  CACHE_SCHEMA_VERSION,
  OFFLINE_CACHE_LIMITS,
  cancelAllCacheWrites,
  clearHubOfflineCache,
  compactTimelineForCache,
  createIndexedDbBackend,
  createMemoryOfflineCacheBackend,
  flushOfflineCacheWrites,
  readShellCache,
  readTimelineCache,
  scheduleShellCacheWrite,
  setOfflineCacheBackend,
  writeShellCacheNow,
  writeTimelineCacheNow,
} from "../src/state/offlineCache";
import { currentHubEpoch } from "../src/state/rpc";
import { createEmptyHubState, loadingBuffers, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { createTestBridge, testConnectedState, testHub, testHubSettings } from "./fixtures/bridge";

const HUB_A: HubEntry = testHub("hub-a", "Hub A", { lanUrls: ["ws://127.0.0.1:8787/ws"] });
const HUB_B: HubEntry = testHub("hub-b", "Hub B", { lanUrls: ["ws://127.0.0.1:8788/ws"] });

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

function sess(id: string, title = id, overrides: Partial<Session> = {}): Session {
  return makeSession({ id, title, provider: "claude", model: "sonnet", ...overrides });
}

function env(seq: number, sessionId: string | null, event: EventEnvelope["event"]): EventEnvelope {
  return { seq, ts: 1000 + seq, session_id: sessionId, event };
}

function makeHarness(options: {
  hubs?: HubEntry[];
  sessionsByHub?: Record<string, Session[]>;
  onInvoke?: (hubId: string, cmd: Command) => Promise<Reply> | Reply | undefined;
}) {
  const hubs = options.hubs ?? [HUB_A];
  const sessionsByHub = options.sessionsByHub ?? {};
  const t = createTestBridge({
    capabilities: { canNativeNotify: true, nativeBackgroundNotify: false },
    listHubs: async () => hubs,
    connect: async (hubId) => {
      const hub = hubs.find((h) => h.hubId === hubId) ?? HUB_A;
      t.emit({ kind: "state_changed", hubId, connection: testConnectedState(hubId, hub.name) });
    },
    disconnect: async () => undefined,
    getHubState: async (hubId) => {
      const hub = hubs.find((h) => h.hubId === hubId) ?? HUB_A;
      return testConnectedState(hubId, hub.name, { latestSeq: 10 });
    },
    invoke: async (hubId, cmd) => {
      const custom = options.onInvoke?.(hubId, cmd);
      if (custom !== undefined) return custom;
      if (cmd.type === "list_sessions") {
        return { type: "sessions", sessions: sessionsByHub[hubId] ?? [] };
      }
      if (cmd.type === "list_providers") return { type: "providers", providers: [] };
      if (cmd.type === "get_hub_settings") {
        return {
          type: "hub_settings",
          ...testHubSettings(hubs.find((h) => h.hubId === hubId)?.name ?? "Hub"),
        };
      }
      if (cmd.type === "list_links") return { type: "links", links: [] };
      if (cmd.type === "list_external_mcps") return { type: "external_mcps", servers: [] };
      if (cmd.type === "probe_provider_quotas") return { type: "quotas", quotas: [] };
      return { type: "ok" };
    },
  });
  return t;
}

describe("Phase 4-C3: IndexedDB 离线缓存、损坏自愈与冷启水合保护", () => {
  let mem: ReturnType<typeof createMemoryOfflineCacheBackend>;
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    mem = createMemoryOfflineCacheBackend();
    setOfflineCacheBackend(mem);
    useMesh.setState({
      ...createEmptyHubState(),
      hubs: [],
      hubId: null,
      connection: { state: "disconnected", reason: null },
      toasts: [],
    });
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    cancelAllCacheWrites();
    setOfflineCacheBackend(null);
    loadingBuffers.clear();
    vi.restoreAllMocks();
  });

  it("IndexedDB 离线缓存支持分层读写、LRU 淘汰、体积截断与无 indexedDB 静默降级", async () => {
    // 1. 无 indexedDB 后端静默降级不抛错
    const noop = createIndexedDbBackend(undefined);
    expect(await noop.readShell("hub-a")).toBeNull();
    expect(await noop.readTimeline("hub-a", "s1")).toBeNull();
    await noop.writeShell({
      schemaVersion: CACHE_SCHEMA_VERSION,
      hubId: "hub-a",
      sessions: [],
      lastActiveId: null,
      updatedAt: 1,
    });
    expect(await noop.listTimelineMeta()).toEqual([]);

    // 2. Shell 防抖写入与刷空
    const s1 = sess("s1", "历史会话 1");
    scheduleShellCacheWrite("hub-a", [s1], "s1");
    expect(mem.shells.size).toBe(0);
    await flushOfflineCacheWrites();
    const shell = await readShellCache("hub-a");
    expect(shell?.sessions.map((x) => x.id)).toEqual(["s1"]);
    expect(shell?.lastActiveId).toBe("s1");

    // 3. 超大图直接剔除（不留空 src 破图）且保留小图，超长文本截断，读取后强制 loaded=false
    const hugeBase64 = "A".repeat(OFFLINE_CACHE_LIMITS.MAX_IMAGE_BASE64_CHARS + 500);
    const hugeText = "X".repeat(OFFLINE_CACHE_LIMITS.MAX_TEXT_CHARS + 500);
    const tl = {
      ...foldEvents(
        [
          env(1, "s1", {
            type: "user_message",
            text: hugeText,
            images: [
              { name: "shot.png", mime_type: "image/png", data_base64: hugeBase64 },
              { name: "small.png", mime_type: "image/png", data_base64: "QUFB" },
            ],
          }),
        ],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    const compacted = compactTimelineForCache(tl);
    expect(compacted?.loaded).toBe(false);
    const userEntry = compacted?.entries[0];
    expect(userEntry?.kind).toBe("user");
    if (userEntry?.kind === "user") {
      expect(userEntry.text.length).toBeLessThan(hugeText.length);
      expect(userEntry.images).toHaveLength(1);
      expect(userEntry.images[0]?.name).toBe("small.png");
      expect(userEntry.images[0]?.data_base64).toBe("QUFB");
    }

    // 3b. 裁掉头部旧条目时同步更新 firstSeq，避免上拉翻页错位断层
    const manyEvents = Array.from(
      { length: OFFLINE_CACHE_LIMITS.MAX_TIMELINE_ENTRIES + 10 },
      (_, i) => env(i + 1, "s-trim", { type: "user_message", text: `msg-${i + 1}`, images: [] }),
    );
    const trimmed = compactTimelineForCache({
      ...foldEvents(manyEvents, EMPTY_TIMELINE),
      loaded: true,
    });
    expect(trimmed?.hasMore).toBe(true);
    expect(trimmed?.firstSeq).toBe(11);

    // 4. 有界 LRU 淘汰：超出 MAX_TIMELINES_PER_HUB 自动删最旧会话
    let clock = 1000;
    vi.spyOn(Date, "now").mockImplementation(() => (clock += 10));
    const total = OFFLINE_CACHE_LIMITS.MAX_TIMELINES_PER_HUB + 4;
    for (let i = 1; i <= total; i += 1) {
      const sampleTl = {
        ...foldEvents(
          [env(i, `s${i}`, { type: "user_message", text: `m${i}`, images: [] })],
          EMPTY_TIMELINE,
        ),
        loaded: true,
      };
      await writeTimelineCacheNow("hub-a", `s${i}`, sampleTl);
    }
    expect(mem.timelines.size).toBe(OFFLINE_CACHE_LIMITS.MAX_TIMELINES_PER_HUB);
    expect(await readTimelineCache("hub-a", "s1")).toBeNull();
    const latest = await readTimelineCache("hub-a", `s${total}`);
    expect(latest?.timeline.loaded).toBe(false);
    expect(latest?.timeline.entries).toHaveLength(1);

    // 5. clearHubOfflineCache 只清对应 Hub 分桶
    await writeShellCacheNow("hub-b", [sess("sb", "B")], "sb");
    await clearHubOfflineCache("hub-a");
    expect(await readShellCache("hub-a")).toBeNull();
    expect(mem.timelines.size).toBe(0);
    expect((await readShellCache("hub-b"))?.hubId).toBe("hub-b");
  });

  it("schemaVersion 不匹配或损坏时自动清旧重建不卡死启动", async () => {
    mem.shells.set("hub-a", {
      schemaVersion: CACHE_SCHEMA_VERSION + 99,
      hubId: "hub-a",
      sessions: [sess("old", "旧版")],
      lastActiveId: "old",
      updatedAt: 1,
    });
    mem.timelines.set("hub-a\0old", { bad: true });
    expect(await readShellCache("hub-a")).toBeNull();
    expect(mem.shells.size).toBe(0);
    // 损坏 shell 快照仅删除 shell 单行，不连坐删除同 Hub 的时间线缓存。
    expect(mem.timelines.size).toBe(1);

    // 写入损坏时间线记录同样自动自愈清空
    mem.timelines.set("hub-a\0bad", {
      schemaVersion: CACHE_SCHEMA_VERSION,
      hubId: "hub-a",
      sessionId: "bad",
      timeline: "not-an-object",
      updatedAt: 2,
    });
    expect(await readTimelineCache("hub-a", "bad")).toBeNull();
    expect(mem.timelines.has("hub-a\0bad")).toBe(false);
    expect(await readTimelineCache("hub-a", "old")).toBeNull();
    expect(mem.timelines.size).toBe(0);
  });

  it("冷启水合瞬间展示缓存且绝不覆盖已到达的线上真源数据，解绑 Hub 时清理分桶", async () => {
    const cachedSess = sess("s-cache", "缓存标题", { updated_at: 10 });
    const liveSess = sess("s-live", "线上最新", { updated_at: 99 });
    const cachedTl = {
      ...foldEvents(
        [env(1, "s-cache", { type: "user_message", text: "缓存对话", images: [] })],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    await writeShellCacheNow("hub-a", [cachedSess], "s-cache");
    await writeTimelineCacheNow("hub-a", "s-cache", cachedTl);

    const listReq = deferred<Reply>();
    const h = makeHarness({
      hubs: [HUB_A, HUB_B],
      sessionsByHub: { "hub-b": [liveSess] },
      onInvoke: (hubId, cmd) =>
        hubId === "hub-a" && cmd.type === "list_sessions" ? listReq.promise : undefined,
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => {
      expect(useMesh.getState().sessions[0]?.id).toBe("s-cache");
      expect(useMesh.getState().timelines["s-cache"]?.entries).toHaveLength(1);
      expect(useMesh.getState().timelines["s-cache"]?.loaded).toBe(false);
    });

    // 线上真源到达后覆盖缓存列表
    listReq.resolve({ type: "sessions", sessions: [liveSess] });
    await waitFor(() => expect(useMesh.getState().sessions[0]?.id).toBe("s-live"));

    // 若线上数据已在水合前就位，旧缓存绝不能反向覆盖线上真源
    useMesh.setState({ hubId: "hub-a", sessions: [liveSess], lastSeq: 50 });
    await hydrateHubOffline("hub-a", currentHubEpoch());
    expect(useMesh.getState().sessions[0]?.id).toBe("s-live");

    // 删除 Hub 时同步清理对应持久化缓存分桶
    await writeShellCacheNow("hub-b", [sess("sb", "B")], "sb");
    await removeHub("hub-b");
    expect(await readShellCache("hub-b")).toBeNull();
  });
});
