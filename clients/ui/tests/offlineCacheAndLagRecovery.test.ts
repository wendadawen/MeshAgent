// Phase 4-C3 单测：IndexedDB 分层离线缓存、漏帧原地无缝替换与聚焦窗口可点击跳转 Toast 分流。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubEntry } from "../src/bridge/interface";
import { makeSession } from "../src/bridge/mockData";
import type { Command, EventEnvelope, Reply, Session } from "../src/protocol";
import { ensureLoaded, loadEarlier, selectSession } from "../src/state/actions";
import { connectHub, removeHub, startConnection } from "../src/state/connection";
import { hydrateHubOffline } from "../src/state/hubSync";
import { announceAlerts } from "../src/state/notify";
import {
  activeNotifyToastKeys,
  clearAllNotifyToasts,
  setNotifyToastNavigator,
} from "../src/state/notifyToast";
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
import { applyTimelineBatch, forgetTimelines, resumeTimeline } from "../src/state/timelineCache";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { createTestBridge, testConnectedState, testHub, testHubSettings } from "./fixtures/bridge";

const HUB_A: HubEntry = testHub("hub-a", "Hub A", { lanUrls: ["ws://127.0.0.1:8787/ws"] });
const HUB_B: HubEntry = testHub("hub-b", "Hub B", { lanUrls: ["ws://127.0.0.1:8788/ws"] });

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function sess(id: string, title = id, overrides: Partial<Session> = {}): Session {
  return makeSession({ id, title, provider: "claude", model: "sonnet", ...overrides });
}

function env(seq: number, sessionId: string | null, event: EventEnvelope["event"]): EventEnvelope {
  return { seq, ts: 1000 + seq, session_id: sessionId, event };
}

function detailOf(session: Session, events: EventEnvelope[]): Reply {
  return {
    type: "session_detail",
    session,
    events,
    has_more: false,
    pending_approvals: [],
    pending_questions: [],
    queue: [],
  };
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
    useMesh.setState({
      ...createEmptyHubState(),
      hubs: [],
      hubId: null,
      connection: { state: "disconnected", reason: null },
      toasts: [],
    });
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

    // 触发漏帧恢复：旧条目原地保留（禁止闪白清空），仅置 loaded=false 与 liveRefreshing=true
    h.emit({ kind: "stream_lagged" });
    const mid = useMesh.getState();
    expect(mid.timelines.s1?.entries).toHaveLength(1);
    expect(mid.timelines.s1?.loaded).toBe(false);
    expect(mid.liveRefreshing).toBe(true);
    expect(mid.sessions[0]?.id).toBe("s1");

    // 重拉回包到达后原子替换并清除刷新标志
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
    expect(after.liveRefreshing).toBe(false);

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

    // 1. 窗口聚焦 + 非当前会话审批请求 -> 弹带「前往查看」的可点击 Toast，不弹系统弹窗
    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [
        env(20, "s2", {
          type: "approval_requested",
          request: {
            id: "ap-1",
            session_id: "s2",
            tool_name: "shell",
            summary: "ls",
            detail: null,
            created_at: 20,
          },
        }),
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
        env(21, "s2", {
          type: "approval_requested",
          request: {
            id: "ap-2",
            session_id: "s2",
            tool_name: "shell",
            summary: "pwd",
            detail: null,
            created_at: 21,
          },
        }),
        env(22, "s2", {
          type: "question_requested",
          request: {
            id: "q-2",
            session_id: "s2",
            items: [{ id: "i1", prompt: "确认？", options: [], multi_select: false }],
            deferred: false,
            awaiting_parent: false,
            created_at: 22,
          },
        }),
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
        env(30, "s2", {
          type: "approval_requested",
          request: {
            id: "ap-turn",
            session_id: "s2",
            tool_name: "shell",
            summary: "rm",
            detail: null,
            created_at: 30,
          },
        }),
      ],
    });
    expect(activeNotifyToastKeys()).toHaveLength(1);
    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [
        env(31, "s2", {
          type: "turn_finished",
          turn_id: "t-1",
          ok: false,
          interrupted: true,
          error: null,
          duration_ms: 10,
          wait_ms: 0,
          model: null,
          provider: "claude",
          usage: null,
        }),
      ],
    });
    expect(activeNotifyToastKeys()).toHaveLength(0);

    // onStreamLagged 自动清理当前 Hub 的过期通知 Toast
    h.emit({
      kind: "envelope_batch",
      hubId: "hub-a",
      envelopes: [
        env(32, "s2", {
          type: "approval_requested",
          request: {
            id: "ap-lag",
            session_id: "s2",
            tool_name: "shell",
            summary: "ls",
            detail: null,
            created_at: 32,
          },
        }),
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
});
