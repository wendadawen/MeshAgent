// 状态同步核心回归：覆盖 focusSync、streamWatch、timelineCache/timeline/timing、sessionLoad 与 seqRolledBack 恢复。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import type { Command, Event, Reply, Session } from "../src/protocol";
import { startConnection } from "../src/state/connection";
import { bindHubFocusSync } from "../src/state/focusSync";
import { setModel } from "../src/state/modelSwitch";
import { addPendingSend, clearAllPendingSends, pendingSendsOf } from "../src/state/pendingSends";
import { clearQueueHeld, getQueueSeq, recordQueueSeq } from "../src/state/queueMeta";
import { currentHubEpoch, setBridge } from "../src/state/rpc";
import { ensureLoaded, loadEarlier } from "../src/state/sessionLoad";
import { ingest, loadingBuffers, useMesh } from "../src/state/store";
import {
  clearWatchedStreamSession,
  confirmStreamWatchImmediate,
  isSessionStreamWatched,
  setStreamUnwatched,
  shouldMarkUnwatchedStale,
} from "../src/state/streamWatch";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import {
  applyTimelineBatch,
  forgetTimelines,
  pruneTimelines,
  trackPage,
} from "../src/state/timelineCache";
import { appendStream, reconcilePending, rollbackTurn } from "../src/state/timelineHelpers";
import {
  EMPTY_TIMING,
  calcFinishedTokRate,
  calcLiveTokRate,
  calcTurnTiming,
  recordStreamTiming,
} from "../src/state/timing";
import type { Timeline, TurnEntry } from "../src/state/types";
import { insertToComposer, openWorkspaceCommit, openWorkspaceFile } from "../src/state/ui";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import {
  deferred,
  flushMicrotasks,
  resetMeshState,
  testApprovalEvent,
  testDetail,
  testEnvelope,
  testQuestionResolvedEvent,
  testSession,
  testTurn,
  testTurnFinished,
} from "./fixtures/domain";

const origHidden = Object.getOwnPropertyDescriptor(document, "hidden");
const origHasFocus = Object.getOwnPropertyDescriptor(document, "hasFocus");
const env = (seq: number, event: Event, ts = seq * 1000) => testEnvelope(seq, "s1", event, ts);
const uMsg = (seq: number, text: string, ts = seq * 1000) =>
  env(seq, { type: "user_message", text, images: [] }, ts);
const tStart = (seq: number, id: string, kind: "chat" | "compact" = "chat", ts = seq * 1000) =>
  env(seq, { type: "turn_started", turn_id: id, kind }, ts);
const tFin = (seq: number, id: string, durationMs = 50) =>
  env(seq, testTurnFinished(id, true, { duration_ms: durationMs }));

function setDocFocusState(focused: boolean, hidden = false) {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
  Object.defineProperty(document, "hasFocus", { configurable: true, value: () => focused });
}

const baseTurn = (over: Partial<TurnEntry> = {}): TurnEntry =>
  testTurn({
    key: "t1",
    ts: 1000,
    hasStart: true,
    parts: [],
    state: "live",
    durationMs: 2000,
    provider: "claude",
    model: "claude-4",
    timing: EMPTY_TIMING,
    ...over,
  });

const mkUsage = (
  out: number,
  extra: Partial<NonNullable<TurnEntry["usage"]>> = {},
): NonNullable<TurnEntry["usage"]> => ({
  input_tokens: 100,
  output_tokens: out,
  total_tokens: 100 + out,
  cache_read_tokens: 0,
  cache_creation_tokens: 0,
  ...extra,
});

let stopConn: (() => void) | null = null;

beforeEach(() => {
  clearWatchedStreamSession();
  forgetTimelines();
  loadingBuffers.clear();
  clearAllPendingSends();
  clearQueueHeld();
  resetMeshState({
    hubId: "hub-a",
    hubName: "Hub A",
    connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 1 },
  });
  setDocFocusState(true, false);
});

afterEach(() => {
  stopConn?.();
  stopConn = null;
  clearWatchedStreamSession();
  forgetTimelines();
  loadingBuffers.clear();
  clearAllPendingSends();
  clearQueueHeld();
  setBridge(null);
  if (origHidden) Object.defineProperty(document, "hidden", origHidden);
  else Reflect.deleteProperty(document, "hidden");
  if (origHasFocus) Object.defineProperty(document, "hasFocus", origHasFocus);
  else Reflect.deleteProperty(document, "hasFocus");
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("focusSync 与 streamWatch 回归", () => {
  it("单调 pushSeq 防 ABA 锁死与失焦重入确认屏障，同 Hub 断线保过滤并支持退避重试与 WKWebView blur 强同步", async () => {
    const s1 = testSession({ id: "s1", title: "A" });
    const s2 = testSession({ id: "s2", title: "B" });
    const gates: Array<ReturnType<typeof deferred<Reply>>> = [];
    const { bridge: b1 } = createTestBridge({
      capabilities: { nativeBackgroundNotify: false },
      invoke: async (_h, cmd: Command): Promise<Reply> =>
        cmd.type === "set_focus"
          ? (gates.push(deferred<Reply>()), gates.at(-1)!.promise)
          : { type: "ok" },
    });
    useMesh.setState({
      activeId: "s1",
      mode: "chat",
      narrowView: "chat",
      sessions: [s1, s2],
      timelines: {
        s1: { ...EMPTY_TIMELINE, loaded: true, loadingMore: true },
        s2: { ...EMPTY_TIMELINE, loaded: true, loadingMore: true },
      },
    });
    const unbind1 = bindHubFocusSync(b1);
    try {
      expect(isSessionStreamWatched("s1")).toBe(true);
      gates[0]!.reject(new Error("initial fail"));
      await flushMicrotasks();
      expect(isSessionStreamWatched("s1")).toBe(false);

      useMesh.setState({ activeId: "s2" });
      useMesh.setState({ activeId: "s1" });
      expect(useMesh.getState().timelines.s1).toMatchObject({ loaded: false, loadingMore: false });
      expect(isSessionStreamWatched("s1")).toBe(false);

      setDocFocusState(false, false);
      window.dispatchEvent(new Event("blur"));
      expect(isSessionStreamWatched("s1")).toBe(false);
      setDocFocusState(true, false);
      window.dispatchEvent(new Event("focus"));

      gates[2]!.reject(new Error("stale ABA fail"));
      await flushMicrotasks();
      gates.at(-1)!.resolve({ type: "ok" });
      await flushMicrotasks();
      expect(isSessionStreamWatched("s1")).toBe(true);
    } finally {
      unbind1();
    }

    vi.useFakeTimers();
    clearWatchedStreamSession();
    let failCount = 2;
    const sent: Array<Extract<Command, { type: "set_focus" }>> = [];
    const { bridge: b2 } = createTestBridge({
      capabilities: { nativeBackgroundNotify: false },
      invoke: async (_h, cmd: Command): Promise<Reply> => {
        if (cmd.type === "set_focus") {
          sent.push(cmd);
          if (failCount-- > 0) throw new Error("transient focus fail");
        }
        return { type: "ok" };
      },
    });
    const expectLast = (session_id: string | null, active: boolean) =>
      expect(sent.at(-1)).toMatchObject({ session_id, active, desktop: true });
    const unbind2 = bindHubFocusSync(b2);
    try {
      await flushMicrotasks();
      expect([sent.length, isSessionStreamWatched("s1")]).toEqual([1, false]);
      await vi.advanceTimersByTimeAsync(500);
      await flushMicrotasks();
      expect([sent.length, isSessionStreamWatched("s1")]).toEqual([2, false]);
      await vi.advanceTimersByTimeAsync(1000);
      await flushMicrotasks();
      expect([sent.length, isSessionStreamWatched("s1")]).toEqual([3, true]);

      failCount = 1;
      window.dispatchEvent(new Event("blur"));
      expectLast(null, false);
      await flushMicrotasks();
      await vi.advanceTimersByTimeAsync(500);
      await flushMicrotasks();
      expectLast(null, false);

      useMesh.setState({ connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 2 } });
      expectLast(null, false);

      window.dispatchEvent(new Event("focus"));
      expectLast("s1", true);
      setDocFocusState(true, true);
      document.dispatchEvent(new Event("visibilitychange"));
      expectLast(null, false);
      setDocFocusState(true, false);
      document.dispatchEvent(new Event("visibilitychange"));
      expectLast("s1", true);
      window.dispatchEvent(new Event("pagehide"));
      expectLast(null, false);

      useMesh.setState({ connection: { state: "reconnecting", attempt: 1 } });
      expect(isSessionStreamWatched("s1")).toBe(false);
      useMesh.setState({ hubId: "hub-b" });
      expect(isSessionStreamWatched("s1")).toBe(true);
    } finally {
      unbind2();
    }
  });
});

describe("timelineCache、timeline 与 timing 回归", () => {
  it("applyTimelineBatch 与 shouldMarkUnwatchedStale 识别漏正文、放行纯元事件、标旧清 loadingMore 与 24 键剪枝", () => {
    setStreamUnwatched();
    const staleEvs = [
      env(1, { type: "text_delta", text: "old" }),
      tFin(2, "t1"),
      tStart(3, "t2"),
      tFin(4, "t2"),
    ];
    const cleanEvs = [tStart(1, "t1"), env(2, { type: "text_delta", text: "body" }), tFin(3, "t1")];
    expect(
      shouldMarkUnwatchedStale("s1", [env(6, { type: "text_delta", text: "hi" }), tFin(5, "t1")]),
    ).toBe(true);
    expect(shouldMarkUnwatchedStale("s1", staleEvs)).toBe(true);
    expect(shouldMarkUnwatchedStale("s1", cleanEvs)).toBe(false);

    const s1 = testSession({ id: "s1" });
    const base = {
      ...foldEvents(
        [
          uMsg(10, "q"),
          tStart(11, "t1"),
          env(12, { type: "text_delta", text: "ans" }),
          tFin(13, "t1"),
        ],
        EMPTY_TIMELINE,
      ),
      loaded: true,
      loadingMore: true,
    };
    const batch = (tl: Timeline, evs: ReturnType<typeof env>[], vis = true) =>
      applyTimelineBatch("s1", tl, evs, vis);

    expect(batch(base, [env(12, { type: "queue_updated", queue: [] })])).toBe(base);
    expect(
      batch(base, [env(50, testQuestionResolvedEvent("q1", { answer: "ok" }))], false),
    ).toMatchObject({
      loaded: true,
      lastSeq: 50,
    });

    const openBase = { ...foldEvents([tStart(60, "t2")], base), loaded: true, loadingMore: true };
    const metaEvs = [
      env(61, { type: "session_updated", session: s1 }),
      env(62, { type: "queue_updated", queue: [] }),
      env(63, { type: "context_updated", used: 100, limit: 1000 }),
    ];
    expect(batch(openBase, metaEvs).loaded).toBe(true);
    expect(batch(openBase, [env(65, testApprovalEvent("ap-open", "s1"))])).toMatchObject({
      loaded: false,
      loadingMore: false,
    });

    useMesh.setState({ hubId: "hub-a", activeId: "s1", timelines: { s1: openBase } });
    ingest([tFin(70, "t2")]);
    expect(useMesh.getState().timelines.s1).toMatchObject({ loaded: false, loadingMore: false });

    const loadedNoOpen = {
      ...foldEvents([uMsg(1, "hi")], EMPTY_TIMELINE),
      loaded: true,
      loadingMore: true,
    };
    expect(foldEvents([tFin(2, "t-orphan")], loadedNoOpen)).toMatchObject({
      loaded: false,
      loadingMore: false,
    });

    const tls: Record<string, Timeline> = { "tracked-1": { ...EMPTY_TIMELINE, loaded: true } };
    for (let i = 0; i < 30; i += 1) tls[`h-${i}`] = { ...EMPTY_TIMELINE, loaded: false };
    trackPage("tracked-1", []);
    const pruned = pruneTimelines(tls, "tracked-1");
    expect(Object.keys(pruned).length).toBeLessThanOrEqual(24);
    expect(pruned["tracked-1"]).toBeDefined();
  });

  it("timeline 折叠与 timing 边界：空页收口、空 delta 回滚、错配/NaN/compact、异步提问与突发/回拨/零输出推理", () => {
    const cur = foldEvents([tStart(10, "t1")]);
    expect(prependOlderEvents([], true, { ...cur, hasMore: true })).toMatchObject({
      hasMore: false,
      firstSeq: 10,
    });

    const t0 = appendStream([], "think", "草稿思考", 1, 100);
    const t1 = appendStream(t0.parts, "text", "", 2, 110);
    expect(t1.parts).toHaveLength(1);
    expect(rollbackTurn(baseTurn({ parts: t1.parts }), "think", 4).parts).toHaveLength(0);

    const tl = foldEvents([
      env(Number.NaN, { type: "text_delta", text: "bad" }),
      env(3, { type: "text_delta", text: "hi" }),
      tStart(1, "live-1"),
      tFin(4, "old-0"),
    ]);
    expect(tl).toMatchObject({ open: 0, lastSeq: 4 });
    expect(tl.entries[0]).toMatchObject({ kind: "turn", turnId: "live-1", state: "live" });
    expect(foldEvents([tStart(1, "c1", "compact"), tFin(2, "c1"), tFin(3, "c1")]).turnCount).toBe(
      1,
    );

    const liveTl = foldEvents([tStart(5, "t-new", "chat", 5000)]);
    const reconciled = reconcilePending(
      liveTl,
      [],
      [
        {
          id: "q-old",
          session_id: "s1",
          items: [],
          deferred: true,
          awaiting_parent: false,
          created_at: 1000,
        },
      ],
    );
    expect(reconciled).toMatchObject({ open: 1 });
    expect(reconciled.entries).toMatchObject([
      { kind: "turn", state: "done" },
      { kind: "turn", turnId: "t-new", state: "live" },
    ]);

    let tm = baseTurn({ ts: 1000 });
    tm = { ...tm, ...recordStreamTiming(tm, 1500, "hello world!", true) };
    const firstEst = tm.genEstTokens;
    tm = { ...tm, ...recordStreamTiming(tm, 1500, "more burst tokens here", true) };
    expect(tm.genEstTokens).toBeGreaterThan(firstEst);

    let back = baseTurn({
      ts: 1000,
      lastStreamAt: 10_000,
      streamSamples: [
        { ts: 9_500, tokens: 10 },
        { ts: 10_000, tokens: 10 },
      ],
    });
    for (const ts of [5_000, 5_500, 6_000])
      back = { ...back, ...recordStreamTiming(back, ts, "abcdefgh", true) };
    const rate = calcLiveTokRate(back, 6_000);
    expect(rate).not.toBeNull();
    expect(Number.isFinite(rate)).toBe(true);

    const ttftTurn = baseTurn({
      ts: 10_000,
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

    const zeroInf = {
      model: "claude-4",
      input_tokens: 100,
      output_tokens: 0,
      cache_read_tokens: 0,
      cache_creation_tokens: 0,
      stream_ms: 500,
    };
    const fallbackTurn = baseTurn({
      state: "done",
      durationMs: 2000,
      usage: mkUsage(80, { inferences: [zeroInf] }),
    });
    const shortStep = { ...zeroInf, output_tokens: 200, stream_ms: 50 };
    expect(
      calcFinishedTokRate({ ...fallbackTurn, usage: mkUsage(200, { inferences: [shortStep] }) })
        ?.rate,
    ).toBe(100);
    expect(calcFinishedTokRate(fallbackTurn)).toEqual({ rate: 40, estimated: false });
    expect(
      calcFinishedTokRate(
        baseTurn({ state: "done", durationMs: 1000, usage: mkUsage(Number.NaN) }),
      ),
    ).toBeNull();
  });
});

describe("sessionLoad、sameSession 与 seqRolledBack 恢复", () => {
  it("ensureLoaded 消乐观气泡/空 collab/同毫秒新标题/新队列，缺回合重拉且已删会话不重试", async () => {
    const s1 = testSession({ id: "s1", title: "旧标题", updated_at: 2000 });
    const oldChild = {
      child_id: "c-old",
      title: "旧子",
      provider: "claude" as const,
      model: "sonnet",
      status: "idle" as const,
      archived: false,
      active_bg_tasks: 0,
      turns: [],
    };
    useMesh.setState({
      sessions: [s1],
      collabs: { s1: [oldChild] },
      collabDirty: { s1: true },
      queues: { s1: [{ id: "q-live", text: "最新排队", images: [] }] },
    });
    recordQueueSeq("s1", 20);
    addPendingSend({
      key: "k1",
      sessionId: "s1",
      text: "你好",
      images: [],
      ts: 2000,
      mode: "send",
    });

    const gate = deferred<Reply>();
    setBridge({ ...createMockBridge(), invoke: vi.fn().mockImplementation(() => gate.promise) });
    const p = ensureLoaded("s1");
    const renamed = { ...s1, title: "新标题", updated_at: 2000 };
    useMesh.setState({ sessions: [renamed] });
    loadingBuffers
      .get("s1")
      ?.events.push(env(5, { type: "session_updated", session: renamed }, 2000));
    gate.resolve(
      testDetail(
        s1,
        [env(4, { type: "user_message", text: "你好", images: [], send_key: "k1" }, 2000)],
        { queue_held: false },
      ),
    );
    await p;
    expect(pendingSendsOf("s1")).toHaveLength(0);
    expect(useMesh.getState().collabs.s1).toEqual([]);
    expect(useMesh.getState().collabDirty.s1).toBeUndefined();
    expect(useMesh.getState().sessions[0]?.title).toBe("新标题");
    expect(useMesh.getState().queues.s1?.map((q) => q.id)).toEqual(["q-live"]);
    expect(getQueueSeq("s1")).toBe(20);

    // 孤儿 turn_finished 重拉；未观察态 turn_started+approval 但会话已删不再重试
    useMesh.setState({ sessions: [s1], timelines: {}, sessionLoadErrors: {} });
    const firstGate = deferred<Reply>();
    const invoke = vi
      .fn<(_hubId: string, cmd: Command) => Promise<Reply>>()
      .mockImplementationOnce(() => firstGate.promise)
      .mockResolvedValue(testDetail(s1, [], { queue_held: false }));
    setBridge({ ...createMockBridge(), invoke });
    const p1 = ensureLoaded("s1");
    loadingBuffers.get("s1")?.events.push(tFin(15, "t-orphan", 1000));
    firstGate.resolve(testDetail(s1, [uMsg(1, "u1")], { queue_held: false }));
    await p1;
    expect(invoke).toHaveBeenCalledTimes(2);

    setStreamUnwatched();
    useMesh.setState({ timelines: {}, sessionLoadErrors: {} });
    const gate2 = deferred<Reply>();
    invoke.mockReset().mockImplementation(() => gate2.promise);
    const p2 = ensureLoaded("s1");
    loadingBuffers
      .get("s1")
      ?.events.push(
        tStart(20, "t2"),
        env(
          21,
          testApprovalEvent("ap1", "s1", { tool_name: "bash", summary: "ls", created_at: 2100 }),
        ),
      );
    useMesh.setState({ sessions: [] });
    gate2.resolve(testDetail(s1, [uMsg(1, "u1")], { queue_held: false }));
    await p2;
    expect(invoke).toHaveBeenCalledTimes(1);
    expect(useMesh.getState().sessionLoadErrors.s1).toBeUndefined();
    confirmStreamWatchImmediate("s1");
  });

  it("loadEarlier 全重叠收口/断线早退/在途标旧静默，sameSession 补全可选字段，seqRolledBack 复位并阻断旧库 RPC", async () => {
    const tl: Timeline = {
      ...foldEvents([uMsg(10, "hi")], EMPTY_TIMELINE),
      loaded: true,
      hasMore: true,
      firstSeq: 10,
      lastSeq: 10,
    };
    const pageGate = deferred<Reply>();
    let calls = 0;
    setBridge({
      ...createMockBridge(),
      invoke: vi.fn().mockImplementation((_h, cmd: Command) => {
        if (cmd.type !== "get_session_history") return Promise.resolve({ type: "ok" });
        calls += 1;
        return calls === 1
          ? Promise.resolve({
              type: "session_history_page",
              events: [uMsg(10, "hi")],
              has_more: true,
            })
          : pageGate.promise;
      }),
    });
    useMesh.setState({ timelines: { s1: tl }, activeId: "s1" });
    await loadEarlier("s1");
    expect(useMesh.getState().timelines.s1).toMatchObject({ hasMore: false, loadingMore: false });

    useMesh.setState({
      connection: { state: "disconnected", reason: null },
      timelines: { s1: tl },
    });
    await loadEarlier("s1");
    expect(calls).toBe(1);

    useMesh.setState({ connection: testConnectedState("hub-a", "Hub A") });
    const req = loadEarlier("s1");
    useMesh.setState({ timelines: { s1: { ...tl, loaded: false, loadingMore: false } } });
    pageGate.reject({ code: "workspace", detail: "stale page error" });
    await req;
    expect(useMesh.getState().toasts).toHaveLength(0);

    const base = testSession({ id: "s1", updated_at: 500 });
    delete base.pending_summary;
    delete base.auto_compact_threshold;
    useMesh.setState({ hubId: "hub-a", sessions: [base] });
    const withSummary: Session = { ...base, pending_summary: "等待确认执行 shell" };
    ingest([env(1, { type: "session_updated", session: withSummary })]);
    expect(useMesh.getState().sessions[0]?.pending_summary).toBe("等待确认执行 shell");
    const withThr = { ...withSummary, auto_compact_threshold: 180_000 };
    ingest([env(2, { type: "session_updated", session: withThr })]);
    expect(useMesh.getState().sessions[0]?.auto_compact_threshold).toBe(180_000);

    const oldSess = testSession({ id: "s-old", title: "旧库会话", updated_at: 100 });
    const setModelGate = deferred<Reply>();
    let sessions: Session[] = [oldSess];
    const h = createTestBridge({
      listHubs: async () => [testHub("hub-a", "Hub A")],
      getHubState: async () => testConnectedState("hub-a", "Hub A", { latestSeq: 50 }),
      invoke: async (_h, cmd: Command) =>
        cmd.type === "set_session_model"
          ? setModelGate.promise
          : defaultHubReply(cmd, { name: "Hub A", sessions }),
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => expect(useMesh.getState().sessions.map((s) => s.id)).toEqual(["s-old"]));

    openWorkspaceFile("s-old", "src/app.ts");
    openWorkspaceCommit("s-old", "abc123");
    insertToComposer("s-old", "@src/app.ts");
    addPendingSend({
      key: "ps-1",
      sessionId: "s-old",
      text: "旧库在途消息",
      images: [],
      ts: 1,
      mode: "send",
    });
    const pendingModel = setModel("s-old", "gpt-5-mini", null, false, false);
    const epochBefore = currentHubEpoch();
    sessions = [];
    const rolled = testConnectedState("hub-a", "Hub A", { latestSeq: 1 });
    h.emit({ kind: "state_changed", hubId: "hub-a", connection: rolled });
    expect(currentHubEpoch()).toBeGreaterThan(epochBefore);
    expect(useMesh.getState()).toMatchObject({
      sessions: [],
      activeId: null,
      panels: {},
      fileOpenRequest: null,
      gitCommitRequest: null,
    });
    // 待插入输入框的引用属于未发送内容，与草稿一样保留
    expect(useMesh.getState().composerInsert?.text).toBe("@src/app.ts");
    expect(pendingSendsOf("s-old")).toHaveLength(0);

    setModelGate.resolve({ type: "session", ...oldSess, model: "gpt-5-mini", updated_at: 200 });
    await pendingModel;
    await flushMicrotasks();
    expect(useMesh.getState().sessions).toEqual([]);
  });
});
