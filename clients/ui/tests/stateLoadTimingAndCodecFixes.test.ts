// 状态层加载竞态、过滤流检测、时间线 LRU、计时边界与离线缓存深校验回归测试。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import type { ClientBridge } from "../src/bridge/interface";
import type { Command, Reply } from "../src/protocol";
import {
  CACHE_SCHEMA_VERSION,
  isValidShellSnapshot,
  isValidTimelineSnapshot,
} from "../src/state/offlineCacheCodec";
import { addPendingSend, hasPendingSends, clearAllPendingSends } from "../src/state/pendingSends";
import { clearQueueHeld, getQueueSeq, recordQueueSeq } from "../src/state/queueMeta";
import { setBridge } from "../src/state/rpc";
import { ensureLoaded, loadEarlier } from "../src/state/sessionLoad";
import { loadingBuffers, useMesh } from "../src/state/store";
import {
  clearWatchedStreamSession,
  confirmStreamWatchImmediate,
  setStreamUnwatched,
  shouldMarkUnwatchedStale,
} from "../src/state/streamWatch";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { forgetTimelines, pruneTimelines, trackPage } from "../src/state/timelineCache";
import {
  EMPTY_TIMING,
  calcFinishedTokRate,
  calcLiveTokRate,
  calcTurnTiming,
  recordStreamTiming,
} from "../src/state/timing";
import type { Timeline, TurnEntry } from "../src/state/types";
import { testConnectedState } from "./fixtures/bridge";
import {
  deferred,
  resetMeshState,
  testEnvelope,
  testSession,
  testTurnFinished,
} from "./fixtures/domain";

function baseTurn(over: Partial<TurnEntry> = {}): TurnEntry {
  return {
    kind: "turn",
    key: "t1",
    ts: 1000,
    hasStart: true,
    parts: [],
    state: "live",
    error: null,
    finishedAt: null,
    durationMs: 2000,
    waitMs: 0,
    provider: "claude",
    model: "claude-4",
    usage: null,
    retry: null,
    compactFrom: null,
    genMs: 0,
    genEstTokens: 0,
    lastStreamAt: null,
    streamSamples: [],
    timing: EMPTY_TIMING,
    ...over,
  };
}

describe("sessionLoad / streamWatch / timelineCache 回归", () => {
  beforeEach(() => {
    resetMeshState({
      hubId: "hub-a",
      hubName: "Hub A",
      connection: testConnectedState("hub-a", "Hub A"),
    });
    loadingBuffers.clear();
    clearAllPendingSends();
    clearQueueHeld();
    clearWatchedStreamSession();
    forgetTimelines();
  });

  afterEach(() => {
    loadingBuffers.clear();
    clearAllPendingSends();
    clearQueueHeld();
    clearWatchedStreamSession();
    forgetTimelines();
    setBridge(null);
    vi.restoreAllMocks();
  });

  it("BUG-208/443/475/898: get_session 消除乐观气泡、空 collab 清脏位、保留同毫秒新标题且不倒灌旧队列", async () => {
    const s1 = testSession({ id: "s1", title: "旧标题", updated_at: 2000 });
    useMesh.setState({
      sessions: [s1],
      collabs: {
        s1: [
          {
            child_id: "c-old",
            title: "旧子会话",
            provider: "claude",
            model: "sonnet",
            status: "idle",
            archived: false,
            turns: [],
          },
        ],
      },
      collabDirty: { s1: true },
      queues: { s1: [{ id: "q-live", text: "最新排队", images: [], queued_at: 20 }] },
    });
    recordQueueSeq("s1", 20);
    addPendingSend({ key: "k1", sessionId: "s1", text: "你好", images: [], ts: 2000 });

    const gate = deferred<Reply>();
    const bridge: ClientBridge = {
      ...createMockBridge(),
      invoke: vi.fn().mockImplementation(() => gate.promise),
    };
    setBridge(bridge);

    const p = ensureLoaded("s1");
    // 在途收到同毫秒新标题 session_updated
    const buf = loadingBuffers.get("s1");
    expect(buf).toBeDefined();
    useMesh.setState({ sessions: [{ ...s1, title: "新标题", updated_at: 2000 }] });
    buf?.events.push(
      testEnvelope(
        5,
        "s1",
        { type: "session_updated", session: { ...s1, title: "新标题", updated_at: 2000 } },
        2000,
      ),
    );
    gate.resolve({
      type: "session_detail",
      session: s1,
      events: [testEnvelope(4, "s1", { type: "user_message", text: "你好", images: [] }, 2000)],
      has_more: false,
      pending_approvals: [],
      pending_questions: [],
      queue: [],
      queue_held: false,
      // 模拟 Rust 省略空 collab（undefined）
    });
    await p;

    expect(hasPendingSends("s1")).toBe(false);
    expect(useMesh.getState().collabs.s1).toEqual([]);
    expect(useMesh.getState().collabDirty.s1).toBeUndefined();
    expect(useMesh.getState().sessions[0]?.title).toBe("新标题");
    expect(useMesh.getState().queues.s1?.map((q) => q.id)).toEqual(["q-live"]);
    expect(getQueueSeq("s1")).toBe(20);
  });

  it("BUG-469/909: loadEarlier 遇空页或全重叠页时收敛 hasMore 终止死循环", async () => {
    const tl: Timeline = {
      ...foldEvents(
        [testEnvelope(10, "s1", { type: "user_message", text: "hi", images: [] })],
        EMPTY_TIMELINE,
      ),
      loaded: true,
      hasMore: true,
      firstSeq: 10,
    };
    useMesh.setState({ timelines: { s1: tl }, activeId: "s1" });
    setBridge({
      ...createMockBridge(),
      invoke: vi.fn().mockResolvedValue({
        type: "session_history_page",
        events: [testEnvelope(10, "s1", { type: "user_message", text: "hi", images: [] })],
        has_more: true,
      }),
    });

    await loadEarlier("s1");
    expect(useMesh.getState().timelines.s1?.hasMore).toBe(false);
    expect(useMesh.getState().timelines.s1?.loadingMore).toBe(false);
  });

  it("BUG-474/897/900: 缺回合 turn_finished 或未观察 turn_started+approval 触发重拉；已删会话不再重试", async () => {
    const s1 = testSession({ id: "s1", updated_at: 100 });
    useMesh.setState({ sessions: [s1] });
    const invoke = vi.fn<(_hubId: string, cmd: Command) => Promise<Reply>>();
    const firstGate = deferred<Reply>();
    invoke
      .mockImplementationOnce(() => firstGate.promise)
      .mockResolvedValue({
        type: "session_detail",
        session: s1,
        events: [],
        has_more: false,
        pending_approvals: [],
        pending_questions: [],
        queue: [],
        queue_held: false,
      });
    setBridge({ ...createMockBridge(), invoke });

    // BUG-474: 缓冲内含孤儿 turn_finished（缺 turn_started）
    const p1 = ensureLoaded("s1");
    loadingBuffers
      .get("s1")
      ?.events.push(
        testEnvelope(15, "s1", testTurnFinished("t-orphan", true, { duration_ms: 1000 })),
      );
    firstGate.resolve({
      type: "session_detail",
      session: s1,
      events: [testEnvelope(1, "s1", { type: "user_message", text: "u1", images: [] })],
      has_more: false,
      pending_approvals: [],
      pending_questions: [],
      queue: [],
      queue_held: false,
    });
    await p1;
    expect(invoke).toHaveBeenCalledTimes(2);

    // BUG-897/900: 未观察态收到 turn_started + approval_requested 无正文，且会话在重试前被删除
    setStreamUnwatched();
    useMesh.setState({ timelines: {}, sessionLoadErrors: {} });
    const gate2 = deferred<Reply>();
    invoke.mockReset().mockImplementation(() => gate2.promise);
    const p2 = ensureLoaded("s1");
    loadingBuffers.get("s1")?.events.push(
      testEnvelope(20, "s1", { type: "turn_started", turn_id: "t2", kind: "chat" }),
      testEnvelope(21, "s1", {
        type: "approval_requested",
        request: {
          id: "ap1",
          session_id: "s1",
          tool_name: "bash",
          summary: "ls",
          detail: null,
          created_at: 2100,
        },
      }),
    );
    // 重试前删除会话
    useMesh.setState({ sessions: [] });
    gate2.resolve({
      type: "session_detail",
      session: s1,
      events: [testEnvelope(1, "s1", { type: "user_message", text: "u1", images: [] })],
      has_more: false,
      pending_approvals: [],
      pending_questions: [],
      queue: [],
      queue_held: false,
    });
    await p2;
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(useMesh.getState().sessionLoadErrors.s1).toBeUndefined();
    confirmStreamWatchImmediate("s1");
  });

  it("BUG-896: shouldMarkUnwatchedStale 按回合检查，批内混杂旧正文与新无正文回合仍标 stale", () => {
    setStreamUnwatched();
    const stale = shouldMarkUnwatchedStale("s1", [
      testEnvelope(1, "s1", { type: "text_delta", text: "old tail" }),
      testEnvelope(2, "s1", testTurnFinished("t1", true)),
      testEnvelope(3, "s1", { type: "turn_started", turn_id: "t2", kind: "chat" }),
      testEnvelope(4, "s1", testTurnFinished("t2", true)),
    ]);
    expect(stale).toBe(true);
    const clean = shouldMarkUnwatchedStale("s1", [
      testEnvelope(1, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
      testEnvelope(2, "s1", { type: "text_delta", text: "body" }),
      testEnvelope(3, "s1", testTurnFinished("t1", true)),
    ]);
    expect(clean).toBe(false);
  });

  it("BUG-910: pruneTimelines 严格限制总条目不超过 MAX_CACHED=24（含离线水合未登记键）", () => {
    const timelines: Record<string, Timeline> = {};
    for (let i = 0; i < 30; i += 1) {
      timelines[`h-${i}`] = { ...EMPTY_TIMELINE, loaded: false };
    }
    timelines["tracked-1"] = { ...EMPTY_TIMELINE, loaded: true };
    trackPage("tracked-1", []);
    const pruned = pruneTimelines(timelines, "tracked-1");
    expect(Object.keys(pruned).length).toBeLessThanOrEqual(24);
    expect(pruned["tracked-1"]).toBeDefined();
  });
});

describe("timing 与 offlineCacheCodec 边界回归", () => {
  it("BUG-049/321/901: 同毫秒突发块保留估算 token；时钟回拨重置滑窗且不误杀 TTFT", () => {
    let t = baseTurn({ ts: 1000 });
    t = { ...t, ...recordStreamTiming(t, 1500, "hello world!", true) };
    const afterFirst = t.genEstTokens;
    // 同毫秒突发块 deltaMs === 0，仍须累加估算 token。
    t = { ...t, ...recordStreamTiming(t, 1500, "more burst tokens here", true) };
    expect(t.genEstTokens).toBeGreaterThan(afterFirst);

    // 时钟回拨：未来样本应被清空，calcLiveTokRate 不归 null 也不虚飙。
    let back = baseTurn({
      ts: 1000,
      lastStreamAt: 10_000,
      streamSamples: [
        { ts: 9_500, tokens: 10 },
        { ts: 10_000, tokens: 10 },
      ],
    });
    back = { ...back, ...recordStreamTiming(back, 5_000, "abcdefgh", true) };
    back = { ...back, ...recordStreamTiming(back, 5_500, "abcdefgh", true) };
    back = { ...back, ...recordStreamTiming(back, 6_000, "abcdefgh", true) };
    const rate = calcLiveTokRate(back, 6_000);
    expect(rate).not.toBeNull();
    expect(Number.isFinite(rate)).toBe(true);

    // hasBlockBeforeFirstOutput 按事件顺序判断，工具位于正文之后且时钟回拨时不误杀 TTFT。
    const ttftTurn = baseTurn({
      ts: 10_000,
      hasStart: true,
      timing: { firstOutputAt: 10_400, firstEstTokens: 2, preBlocked: false, streamChunks: 2 },
      parts: [
        { kind: "text", id: "txt1", text: "first output" },
        {
          kind: "tool",
          id: "tool1",
          name: "bash",
          input: "ls",
          output: "ok",
          ok: true,
          startedAt: 9_000,
          durationMs: 100,
        },
      ],
    });
    expect(calcTurnTiming(ttftTurn).ttft).toEqual({ value: 400, estimated: false });
  });

  it("BUG-775/902: inferences 全为 0 输出时回退 turn.usage.output_tokens 且拒绝 NaN/Infinity", () => {
    const turn = baseTurn({
      state: "done",
      durationMs: 2000,
      usage: {
        input_tokens: 100,
        output_tokens: 80,
        total_tokens: 180,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        inferences: [
          {
            model: "claude-4",
            input_tokens: 100,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            stream_ms: 500,
          },
        ],
      },
    });
    const tps = calcFinishedTokRate(turn);
    expect(tps).toEqual({ rate: 40, estimated: false });

    const nanTurn = baseTurn({
      state: "done",
      durationMs: 1000,
      usage: {
        input_tokens: 10,
        output_tokens: Number.NaN,
        total_tokens: Number.NaN,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
      },
    });
    expect(calcFinishedTokRate(nanTurn)).toBeNull();
  });

  it("BUG-296/892/893: 离线缓存深校验拦截残缺 sessions/lastActiveId/NaN/turns.parts/streamSamples", () => {
    expect(
      isValidShellSnapshot(
        {
          schemaVersion: CACHE_SCHEMA_VERSION,
          hubId: "h1",
          sessions: [null, { bad: true }],
          lastActiveId: null,
          updatedAt: 1,
        },
        "h1",
      ),
    ).toBe(false);
    expect(
      isValidShellSnapshot(
        {
          schemaVersion: CACHE_SCHEMA_VERSION,
          hubId: "h1",
          sessions: [],
          lastActiveId: 123,
          updatedAt: 1,
        },
        "h1",
      ),
    ).toBe(false);
    expect(
      isValidShellSnapshot(
        {
          schemaVersion: CACHE_SCHEMA_VERSION,
          hubId: "h1",
          sessions: [],
          lastActiveId: null,
          updatedAt: Number.NaN,
        },
        "h1",
      ),
    ).toBe(false);

    expect(
      isValidTimelineSnapshot(
        {
          schemaVersion: CACHE_SCHEMA_VERSION,
          hubId: "h1",
          sessionId: "s1",
          updatedAt: 100,
          timeline: {
            ...EMPTY_TIMELINE,
            entries: [{ kind: "turn", key: "t1", ts: 1, state: "done", parts: "broken" }],
          },
        },
        "h1",
        "s1",
      ),
    ).toBe(false);
    expect(
      isValidTimelineSnapshot(
        {
          schemaVersion: CACHE_SCHEMA_VERSION,
          hubId: "h1",
          sessionId: "s1",
          updatedAt: 100,
          timeline: {
            ...EMPTY_TIMELINE,
            entries: [
              {
                ...baseTurn({ state: "done" }),
                streamSamples: [{ ts: Number.NaN, tokens: 1 }],
              },
            ],
          },
        },
        "h1",
        "s1",
      ),
    ).toBe(false);
  });
});
