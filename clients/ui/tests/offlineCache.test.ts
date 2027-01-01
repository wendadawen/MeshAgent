// Phase 4-C3 单测（缓存篇）：IndexedDB 分层离线缓存、LRU 淘汰、损坏自愈与冷启水合保护。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Reply } from "../src/protocol";
import { removeHub, startConnection } from "../src/state/connection";
import { hydrateHubOffline } from "../src/state/hubSync";
import { applyCollabTurnUpdated, patchCollabOnSessionUpdated } from "../src/state/collabModel";
import {
  getNewChatProviderSelection,
  patchNewChatDraft,
  switchHubDrafts,
} from "../src/state/drafts";
import { commitCreatedNewChatDraft } from "../src/state/drafts";
import {
  CACHE_SCHEMA_VERSION,
  OFFLINE_CACHE_LIMITS,
  compactTimelineForCache,
  isValidShellSnapshot,
  isValidTimelineSnapshot,
  timelineKey,
} from "../src/state/offlineCacheCodec";
import {
  cancelAllCacheWrites,
  clearAllOfflineCache,
  clearHubOfflineCache,
  flushOfflineCacheWrites,
  readShellCache,
  readTimelineCache,
  scheduleShellCacheWrite,
  setOfflineCacheBackend,
  writeShellCacheNow,
  writeTimelineCacheNow,
} from "../src/state/offlineCache";
import { createIndexedDbBackend } from "../src/state/offlineCacheIdb";
import { currentHubEpoch } from "../src/state/rpc";
import { loadingBuffers, useMesh } from "../src/state/store";
import { createAlertBatcher } from "../src/state/alertBatch";
import { applyTimelineBatch, forgetTimelines, resumeTimeline } from "../src/state/timelineCache";
import { reconcilePending } from "../src/state/timelineHelpers";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { resetMeshState } from "./fixtures/domain";
import {
  HUB_A,
  HUB_B,
  createMemoryOfflineCacheBackend,
  deferred,
  env,
  makeHarness,
  sess,
} from "./fixtures/offlineCacheHarness";

describe("Phase 4-C3: IndexedDB 离线缓存、损坏自愈与冷启水合保护", () => {
  let mem: ReturnType<typeof createMemoryOfflineCacheBackend>;
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    mem = createMemoryOfflineCacheBackend();
    setOfflineCacheBackend(mem);
    resetMeshState();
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

  it("防抖写排程捕获代际且 flush 同步入队阻断复活；codec 校验新字段且 collabModel/drafts 防原型键", async () => {
    // 1. 排程防抖写后立即 clearHubOfflineCache / clearAllOfflineCache，旧数据不得复活
    const s1 = sess("s1", "旧会话");
    scheduleShellCacheWrite("hub-deb", [s1], "s1");
    const flushP = flushOfflineCacheWrites();
    const clearP = clearHubOfflineCache("hub-deb");
    await Promise.all([flushP, clearP]);
    expect(await readShellCache("hub-deb")).toBeNull();

    scheduleShellCacheWrite("hub-all", [s1], "s1");
    const flushAllP = flushOfflineCacheWrites();
    const clearAllP = clearAllOfflineCache();
    await Promise.all([flushAllP, clearAllP]);
    expect(await readShellCache("hub-all")).toBeNull();

    // 2. isValidShellSnapshot 校验 cwd/model/parent_id 安全键
    const makeShell = (session: unknown) => ({
      schemaVersion: CACHE_SCHEMA_VERSION,
      hubId: "h1",
      sessions: [session],
      lastActiveId: null,
      updatedAt: 1,
    });
    expect(isValidShellSnapshot(makeShell({ ...s1, parent_id: "constructor" }), "h1")).toBe(false);
    expect(isValidShellSnapshot(makeShell({ ...s1, parent_id: "__proto__" }), "h1")).toBe(false);
    expect(isValidShellSnapshot(makeShell({ ...s1, cwd: 123 }), "h1")).toBe(false);
    expect(isValidShellSnapshot(makeShell({ ...s1, model: 456 }), "h1")).toBe(false);
    expect(isValidShellSnapshot(makeShell(s1), "h1")).toBe(true);
    // Rust null_as_default 字段（null/undefined）兼容旧版合法缓存
    expect(
      isValidShellSnapshot(
        makeShell({
          ...s1,
          agent_models: null,
          auto_compact_threshold: null,
          pending_summary: null,
        }),
        "h1",
      ),
    ).toBe(true);

    // 3. isValidTimelineSnapshot 校验 rollbackSteps
    const baseTurn = foldEvents(
      [env(1, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" })],
      EMPTY_TIMELINE,
    ).entries[0]!;
    const makeTlSnap = (entry: unknown) => ({
      schemaVersion: CACHE_SCHEMA_VERSION,
      key: timelineKey("h1", "s1"),
      hubId: "h1",
      sessionId: "s1",
      timeline: { ...EMPTY_TIMELINE, entries: [entry] },
      updatedAt: 1,
    });
    expect(
      isValidTimelineSnapshot(
        makeTlSnap({ ...baseTurn, rollbackSteps: [{ kind: "bad", chars: 1 }] }),
        "h1",
        "s1",
      ),
    ).toBe(false);
    expect(
      isValidTimelineSnapshot(
        makeTlSnap({ ...baseTurn, rollbackSteps: [{ kind: "text", chars: -1 }] }),
        "h1",
        "s1",
      ),
    ).toBe(false);
    expect(
      isValidTimelineSnapshot(
        makeTlSnap({ ...baseTurn, rollbackSteps: [{ kind: "think", chars: 3 }] }),
        "h1",
        "s1",
      ),
    ).toBe(true);

    // 4. collabModel 与 commitCreatedNewChatDraft 防御原型链键
    expect(() =>
      applyCollabTurnUpdated(
        {
          hubId: "h1",
          sessions: [],
          collabs: {},
          collabDirty: {},
          collabTurnEvents: {},
        },
        null,
        {
          parent_id: "constructor",
          child_id: "c1",
          turn_id: "t1",
          round: 1,
          status: "running",
          start_seq: 1,
          end_seq: null,
          created_at: 1,
          handled_at: null,
          finished_at: null,
          summary: null,
          error: null,
        },
      ),
    ).not.toThrow();
    expect(() =>
      patchCollabOnSessionUpdated({}, {}, { ...s1, parent_id: "__proto__" }),
    ).not.toThrow();

    const draftSlice = {
      hubId: "h1",
      hubs: [{ hubId: "h1" }],
      drafts: {},
      newChat: null,
      hubDrafts: {},
    };
    const emptyDraft = { text: "hi", images: [] };
    expect(
      commitCreatedNewChatDraft(draftSlice, "h1", "constructor", "s1", emptyDraft, true, true),
    ).toEqual({});
    expect(
      commitCreatedNewChatDraft(draftSlice, "h1", "k1", "__proto__", emptyDraft, true, true),
    ).toEqual({});
  });

  it("timelineCache 后台乱序不吞消息、合成 pending-* 回合决议闭合、alertBatch 拦截归档提醒", () => {
    const delta = (seq: number, text: string) => env(seq, "s1", { type: "text_delta", text });
    const base = {
      ...foldEvents([
        env(1, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
        delta(2, "A"),
      ]),
      loaded: true,
    };
    applyTimelineBatch("s1", base, [delta(10, "C")], false);
    const visible = applyTimelineBatch("s1", base, [delta(5, "B")], true);
    expect(visible.entries[0]).toMatchObject({ parts: [{ text: "ABC" }] });
    // 1. 后台会话乱序收到 seq=12 再 seq=11：保留 seq=11 且不提前推进 tl.lastSeq 过间隙
    forgetTimelines();
    const baseTl = {
      ...foldEvents(
        [env(10, "s-ooo", { type: "user_message", text: "q", images: [] })],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    const after12 = applyTimelineBatch(
      "s-ooo",
      baseTl,
      [env(12, "s-ooo", { type: "text_delta", text: "world" })],
      false,
    );
    expect(after12.lastSeq).toBe(10);
    const after11 = applyTimelineBatch(
      "s-ooo",
      after12,
      [
        env(11, "s-ooo", { type: "turn_started", turn_id: "t-ooo", kind: "chat" }),
        env(13, "s-ooo", {
          type: "turn_finished",
          turn_id: "t-ooo",
          ok: true,
          interrupted: false,
          error: null,
          duration_ms: 10,
          wait_ms: 0,
          provider: "claude",
          model: "sonnet",
          usage: null,
        }),
      ],
      false,
    );
    expect(after11.lastSeq).toBe(10);
    const resumed = resumeTimeline("s-ooo", after11);
    expect(resumed.lastSeq).toBe(13);
    expect(resumed.open).toBeNull();
    const oooTurn = resumed.entries[1];
    expect(oooTurn?.kind === "turn" && oooTurn.state).toBe("done");
    expect(
      oooTurn?.kind === "turn" &&
        oooTurn.parts.some((p) => p.kind === "text" && p.text === "world"),
    ).toBe(true);

    // 2. 合成 pending-* 回合解决全部非 deferred 审批后立即收口为 state:"done" 且 open:null
    const pendingTl = reconcilePending(
      { ...EMPTY_TIMELINE, loaded: true, lastSeq: 1 },
      [
        {
          id: "ap-synth",
          session_id: "s-p",
          tool_name: "bash",
          summary: "ls",
          detail: null,
          created_at: 2000,
        },
      ],
      [],
    );
    expect(pendingTl.open).toBe(0);
    const settledTl = foldEvents(
      [
        env(2, "s-p", {
          type: "approval_resolved",
          approval_id: "ap-synth",
          decision: "allow",
        }),
      ],
      pendingTl,
    );
    expect(settledTl.open).toBeNull();
    expect(settledTl.entries[0]?.kind === "turn" && settledTl.entries[0].state).toBe("done");

    // 3. alertBatch 拦截已归档会话的同批与迟到提醒
    const batcher = createAlertBatcher();
    const archAlert = {
      title: "已归档",
      kind: "done" as const,
      error: null,
      away: true,
      target: { hubId: "hub-a", sessionId: "s-arch", kind: "done" as const, turnId: "t1" },
    };
    const apAlert = {
      title: "已归档",
      kind: "approval" as const,
      error: null,
      away: true,
      target: { hubId: "hub-a", sessionId: "s-arch", kind: "approval" as const, requestId: "a1" },
    };
    expect(
      batcher.processBatch(
        "hub-a",
        [
          env(1, "s-arch", {
            type: "session_updated",
            session: sess("s-arch", "已归档", { archived: true, updated_at: 100 }),
          }),
          env(2, "s-arch", {
            type: "turn_finished",
            turn_id: "t1",
            ok: true,
            interrupted: false,
            error: null,
            duration_ms: 1,
            wait_ms: 0,
            provider: "claude",
            model: "sonnet",
            usage: null,
          }),
        ],
        [archAlert],
      ),
    ).toEqual([]);
    expect(
      batcher.processBatch(
        "hub-a",
        [
          env(3, "s-arch", {
            type: "approval_requested",
            request: {
              id: "a1",
              session_id: "s-arch",
              tool_name: "bash",
              summary: "rm",
              detail: null,
              created_at: 3,
            },
          }),
        ],
        [apAlert],
      ),
    ).toEqual([]);
  });

  it("终态 collab_turn_updated 落到 waiting_approval 标脏同步；NewChatDraft 按 provider 缓存 selected", () => {
    const waitingTurn = {
      parent_id: "p1",
      child_id: "c1",
      turn_id: "t1",
      round: 1,
      status: "running" as const,
      start_seq: 1,
      end_seq: null,
      created_at: 1,
      handled_at: null,
      finished_at: null,
      summary: null,
      error: null,
    };
    const next = applyCollabTurnUpdated(
      {
        hubId: "h1",
        sessions: [],
        collabs: {
          p1: [
            {
              child_id: "c1",
              title: "子",
              provider: "codex",
              model: "gpt-5",
              status: "waiting_approval",
              archived: false,
              active_bg_tasks: 0,
              turns: [waitingTurn],
            },
          ],
        },
        collabDirty: {},
        collabTurnEvents: {},
      },
      null,
      { ...waitingTurn, status: "done", end_seq: 10, finished_at: 10 },
    );
    expect(next.collabs.p1?.[0]?.status).toBe("waiting_approval");
    expect(next.collabDirty.p1).toBe(true);

    const codexSel = {
      provider: "codex" as const,
      model: "gpt-5",
      effort: "high",
      fast: true,
      thinking: false,
      context_tier: null,
    };
    const claudeSel = {
      provider: "claude" as const,
      model: "sonnet",
      effort: null,
      fast: false,
      thinking: true,
      context_tier: null,
    };
    let draft = patchNewChatDraft(
      {
        key: "k1",
        dir: null,
        noDir: true,
        selectedByProvider: JSON.parse(
          '{"__proto__":{"model":"evil"},"constructor":{"model":"x"}}',
        ),
      },
      { selected: codexSel },
    );
    draft = patchNewChatDraft(draft, { selected: claudeSel });
    expect(getNewChatProviderSelection(draft, "codex")).toEqual(codexSel);
    expect(getNewChatProviderSelection(draft, "claude")).toEqual(claudeSel);
    expect(Object.prototype.hasOwnProperty.call(draft.selectedByProvider, "__proto__")).toBe(false);
    expect(Object.prototype.hasOwnProperty.call(draft.selectedByProvider, "constructor")).toBe(
      false,
    );

    const dirtyDrafts = JSON.parse(
      '{"__proto__":{"text":"evil","images":[]},"constructor":{"text":"x","images":[]},"s1":{"text":"ok","images":[]}}',
    );
    const switched = switchHubDrafts(
      { drafts: dirtyDrafts, newChat: null, hubDrafts: {} },
      "h1",
      null,
    );
    expect(Object.keys(switched.hubDrafts.h1?.drafts ?? {})).toEqual(["s1"]);
    expect(Object.getPrototypeOf(switched.hubDrafts.h1?.drafts)).toBeNull();
  });
});
