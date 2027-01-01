// 状态同步与离线缓存回归：离线缓存持续更新与静态收尾、reconcilePending/上翻去重、漏帧丢弃补齐、重连补拉协作、队列水位守卫与返回栈/面板状态契约。

import { renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { CollabChild, QuestionRequest, Reply } from "../src/protocol";
import { openNewChat, selectSession, startChat, switchSessionAgent } from "../src/state/actions";
import { createAlertBatcher } from "../src/state/alertBatch";
import { BACK_PRIORITY, dispatchBack, registerBackHandler } from "../src/state/back";
import { startConnection } from "../src/state/connection";
import { CACHE_SCHEMA_VERSION, compactTimelineForCache } from "../src/state/offlineCacheCodec";
import {
  cancelAllCacheWrites,
  flushOfflineCacheWrites,
  readShellCache,
  readTimelineCache,
  setOfflineCacheBackend,
} from "../src/state/offlineCache";
import { usePrefs } from "../src/state/prefs";
import { clearQueueHeld, getQueueSeq, setQueueHeld, useQueueHeld } from "../src/state/queueMeta";
import { bumpHubEpoch, setBridge } from "../src/state/rpc";
import { resumeQueue } from "../src/state/sessionOps";
import { ingest, loadingBuffers, resumeVisibleTimeline, useMesh } from "../src/state/store";
import { isSessionStreamWatched } from "../src/state/streamWatch";
import { EMPTY_TIMELINE, foldEvents, prependOlderEvents } from "../src/state/timeline";
import { reconcilePending } from "../src/state/timelineHelpers";
import { forgetTimelines } from "../src/state/timelineCache";
import { applyDecision } from "../src/state/timelineHelpers";
import { togglePanel } from "../src/state/ui";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";
import {
  resetMeshState,
  testApprovalEvent,
  testQuestionEvent,
  testQuestionResolvedEvent,
  testTurnFinished,
} from "./fixtures/domain";
import {
  HUB_A,
  createMemoryOfflineCacheBackend,
  deferred,
  detailOf,
  env,
  makeHarness,
  sess,
} from "./fixtures/offlineCacheHarness";

describe("状态同步、离线缓存与交互基础契约回归", () => {
  let mem: ReturnType<typeof createMemoryOfflineCacheBackend>;
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    window.localStorage.clear();
    mem = createMemoryOfflineCacheBackend();
    setOfflineCacheBackend(mem);
    clearQueueHeld();
    forgetTimelines();
    usePrefs.setState({ panelMaximized: false, panelExpanded: false });
    resetMeshState();
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    cancelAllCacheWrites();
    setOfflineCacheBackend(null);
    clearQueueHeld();
    forgetTimelines();
    loadingBuffers.clear();
    vi.restoreAllMocks();
  });

  it("P1-2: 离线缓存持续更新（ingest / resumeVisibleTimeline / startChat / switchSessionAgent）与静态收尾归一化", async () => {
    const s1 = sess("s1", "主会话");
    const s2 = sess("s2", "后台会话");
    const created = sess("s-new", "新建会话", { updated_at: 500 });
    const h = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [s1, s2] },
      onInvoke: (_hubId, cmd) => {
        if (cmd.type === "create_session") return { type: "session", ...created };
        if (cmd.type === "send_message") {
          return { type: "message_accepted", queued: false, queue_id: null };
        }
        if (cmd.type === "switch_session_agent") {
          return {
            type: "session",
            ...created,
            provider: cmd.provider,
            model: cmd.model ?? "claude-4",
            updated_at: 600,
          };
        }
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => {
      const st = useMesh.getState();
      expect(st.connection.state).toBe("connected");
      expect(st.sessions).toHaveLength(2);
    });

    // 先切至 s1 并等待 focusSync 完成 SetFocus 确认，避免在途 SetFocus 标旧随后预置的 loaded 时间线。
    useMesh.setState({ activeId: "s1", mode: "chat", narrowView: "chat" });
    await waitFor(() => expect(isSessionStreamWatched("s1")).toBe(true));

    // 预置已加载时间线：前台 s1 与后台 s2
    const loadedEmpty = { ...EMPTY_TIMELINE, loaded: true };
    useMesh.setState({
      timelines: { s1: loadedEmpty, s2: loadedEmpty },
    });
    await flushOfflineCacheWrites();
    mem.timelines.clear();

    // 1. 纯流式 text_delta 不触发落盘，user_message / turn_finished / agent_switched 触发防抖落盘
    ingest([
      env(10, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
      env(11, "s1", { type: "text_delta", text: "流式草稿" }),
    ]);
    await flushOfflineCacheWrites();
    expect(mem.timelines.has("hub-a\0s1")).toBe(false);

    ingest([
      env(12, "s1", {
        type: "tool_started",
        call_id: "c1",
        name: "bash",
        input_summary: "cargo test",
      }),
      env(13, "s1", { type: "user_steered", turn_id: "t1", text: "补充要求", images: [] }),
    ]);
    await flushOfflineCacheWrites();
    const midSnap = await readTimelineCache("hub-a", "s1");
    expect(midSnap?.timeline.open).toBeNull();
    expect(midSnap?.timeline.userPending).toBe(false);
    const midTurn = midSnap?.timeline.entries[0];
    expect(midTurn?.kind).toBe("turn");
    if (midTurn?.kind === "turn") {
      expect(midTurn.state).toBe("done");
      const toolPart = midTurn.parts.find((p) => p.kind === "tool");
      expect(toolPart?.kind === "tool" ? toolPart.ok : null).toBe(false);
    }

    // 2. 后台会话 s2 在不可见时缓存增量，切回可见调用 resumeVisibleTimeline 后落盘时间线快照
    ingest([
      env(20, "s2", { type: "user_message", text: "后台提问", images: [] }),
      env(21, "s2", { type: "turn_started", turn_id: "t2", kind: "chat" }),
      env(22, "s2", { type: "text_delta", text: "后台回答" }),
      env(23, "s2", testTurnFinished("t2", true)),
    ]);
    await flushOfflineCacheWrites();
    expect(mem.timelines.has("hub-a\0s2")).toBe(false);

    useMesh.setState({ activeId: "s2" });
    resumeVisibleTimeline();
    await flushOfflineCacheWrites();
    const s2Snap = await readTimelineCache("hub-a", "s2");
    expect(s2Snap?.timeline.entries).toHaveLength(2);
    expect(s2Snap?.timeline.open).toBeNull();

    // 3. startChat 与 switchSessionAgent 更新会话列表壳缓存
    openNewChat({ dir: "/repo" });
    const key = useMesh.getState().newChat!.key;
    expect(
      await startChat(
        key,
        {
          provider: "codex",
          model: "gpt-5",
          effort: null,
          fast: false,
          thinking: false,
          dir: "/repo",
          permission: "auto",
        },
        { text: "你好", images: [] },
      ),
    ).toBe(true);
    await flushOfflineCacheWrites();
    const shellAfterCreate = await readShellCache("hub-a");
    expect(shellAfterCreate?.sessions.some((s) => s.id === "s-new")).toBe(true);
    expect(shellAfterCreate?.lastActiveId).toBe("s-new");

    expect(
      await switchSessionAgent({
        sessionId: "s-new",
        provider: "claude",
        model: "claude-4",
        effort: null,
        fast: false,
        thinking: false,
      }),
    ).toBe(true);
    await flushOfflineCacheWrites();
    const shellAfterSwitch = await readShellCache("hub-a");
    expect(shellAfterSwitch?.sessions.find((s) => s.id === "s-new")?.provider).toBe("claude");

    // 4. 旧版遗留的未闭合 live 快照在 readTimelineCache 水合期同样被静态收尾
    const rawLive = foldEvents(
      [
        env(1, "s-legacy", { type: "user_message", text: "旧问题", images: [] }),
        env(2, "s-legacy", { type: "turn_started", turn_id: "tl", kind: "chat" }),
        env(3, "s-legacy", {
          type: "tool_started",
          call_id: "tc",
          name: "read",
          input_summary: "a.ts",
        }),
      ],
      EMPTY_TIMELINE,
    );
    expect(compactTimelineForCache(rawLive)?.open).toBeNull();
    mem.timelines.set("hub-a\0s-legacy", {
      schemaVersion: CACHE_SCHEMA_VERSION,
      key: "hub-a\0s-legacy",
      hubId: "hub-a",
      sessionId: "s-legacy",
      timeline: { ...rawLive, loaded: true },
      updatedAt: 100,
    });
    const hydrated = await readTimelineCache("hub-a", "s-legacy");
    expect(hydrated?.timeline.open).toBeNull();
    expect(hydrated?.timeline.userPending).toBe(false);
    const legTurn = hydrated?.timeline.entries[1];
    expect(legTurn?.kind).toBe("turn");
    if (legTurn?.kind === "turn") {
      expect(legTurn.state).toBe("done");
      expect(legTurn.parts[0]?.kind === "tool" ? legTurn.parts[0].ok : null).toBe(false);
    }
  });

  it("P1-3: reconcilePending 异步提问不伪造 live 回合，prependOlderEvents 去重合成卡并全量回填已结案决策", () => {
    const deferredReq: QuestionRequest = {
      id: "q-def",
      session_id: "s1",
      created_at: 2_000,
      deferred: true,
      awaiting_parent: false,
      items: [
        {
          id: "i1",
          prompt: "确认部署？",
          options: [],
          multi_select: false,
          required: false,
          allow_text: true,
        },
      ],
    };
    const newerPage = foldEvents(
      [
        env(50, "s1", { type: "user_message", text: "后续讨论", images: [] }),
        env(51, "s1", { type: "turn_started", turn_id: "t50", kind: "chat" }),
        env(52, "s1", { type: "text_delta", text: "已完成" }),
        env(53, "s1", testTurnFinished("t50", true)),
      ],
      EMPTY_TIMELINE,
    );

    // 1. base.open === null 且全为 deferred 提问时，合成回合 state="done" 且 open=null
    const reconciled = reconcilePending(newerPage, [], [deferredReq]);
    expect(reconciled.open).toBeNull();
    const synthetic = reconciled.entries.at(-1);
    expect(synthetic?.kind).toBe("turn");
    if (synthetic?.kind === "turn") {
      expect(synthetic.key).toBe("pending-2000");
      expect(synthetic.state).toBe("done");
    }

    // 2. 用户在向上翻页前回答了该异步提问（仅落入合成 pending 回合），随后上翻加载出真实旧页：
    //    真实卡片获得回答回填，且空合成 pending-* 回合自动移除
    const answered = foldEvents(
      [env(54, "s1", testQuestionResolvedEvent("q-def", { answer: "同意上线" }))],
      reconciled,
    );
    const olderEvents = [
      env(10, "s1", { type: "turn_started", turn_id: "t10", kind: "chat" }),
      env(11, "s1", testQuestionEvent("q-def", "s1", { deferred: true, created_at: 2_000 })),
      env(12, "s1", testTurnFinished("t10", true)),
    ];
    const stitched = prependOlderEvents(olderEvents, false, answered);
    expect(stitched.open).toBeNull();
    expect(stitched.entries.some((e) => e.key.startsWith("pending-"))).toBe(false);
    const realTurn = stitched.entries[0];
    expect(realTurn?.kind).toBe("turn");
    if (realTurn?.kind === "turn") {
      expect(realTurn.parts[0]).toMatchObject({
        kind: "question",
        id: "q-def",
        answer: "同意上线",
        cancelled: false,
      });
    }

    // 3. applyDecision 遍历更新全部匹配 cardKey 的条目后再返回 true
    const dupEntries = [...reconciled.entries, ...foldEvents(olderEvents, EMPTY_TIMELINE).entries];
    expect(
      applyDecision(dupEntries, "question:q-def", {
        kind: "question",
        answer: "全部同步",
        by: "human",
        resolvedAt: 9_999,
      }),
    ).toBe(true);
    const matchedAnswers = dupEntries.flatMap((e) =>
      e.kind === "turn"
        ? e.parts.flatMap((p) => (p.kind === "question" && p.id === "q-def" ? [p.answer] : []))
        : [],
    );
    expect(matchedAnswers).toEqual(["全部同步", "全部同步"]);
  });

  it("P1-4: stream_lagged 调用 discardCatchup 丢弃半截补齐审批，杜绝弹出僵尸审批 Toast", async () => {
    const batcher = createAlertBatcher();
    batcher.onConnected("hub-a", 50, true);
    const rawAlert = {
      title: "后台会话",
      kind: "approval" as const,
      error: null,
      away: true,
      target: {
        hubId: "hub-a",
        sessionId: "s2",
        kind: "approval" as const,
        requestId: "ap-half",
      },
    };
    expect(
      batcher.processBatch(
        "hub-a",
        [env(20, "s2", testApprovalEvent("ap-half", "s2", { created_at: 20 }))],
        [rawAlert],
      ),
    ).toEqual([]);
    batcher.discardCatchup("hub-a");
    expect(batcher.flushCatchup("hub-a")).toEqual([]);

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

  it("P1-5: 首次产生子协作跨断线窗口时，重连与恢复会话列表后自动补拉活跃会话的 collabDirty", async () => {
    const parent = sess("p1", "父会话");
    const child = sess("c1", "子协作", { parent_id: "p1", updated_at: 200 });
    const collabSnap: CollabChild[] = [
      {
        child_id: "c1",
        title: "子协作",
        provider: "codex",
        model: "gpt-5",
        status: "running",
        archived: false,
        active_bg_tasks: 0,
        turns: [],
      },
    ];
    let includeChild = false;
    let collabCalls = 0;
    const h = makeHarness({
      hubs: [HUB_A],
      sessionsByHub: { "hub-a": [parent] },
      onInvoke: (_hubId, cmd) => {
        if (cmd.type === "list_sessions") {
          return { type: "sessions", sessions: includeChild ? [parent, child] : [parent] };
        }
        if (cmd.type === "get_session" && cmd.session_id === "p1") {
          return detailOf(parent, [
            env(1, "p1", { type: "user_message", text: "开始协作", images: [] }),
            env(2, "p1", { type: "turn_started", turn_id: "tp1", kind: "chat" }),
            env(3, "p1", testTurnFinished("tp1", true)),
          ]);
        }
        if (cmd.type === "get_collab_snapshot" && cmd.parent_id === "p1") {
          collabCalls += 1;
          return { type: "collab_snapshot", collab: collabSnap };
        }
        return undefined;
      },
    });
    stopConn = startConnection(h.bridge);
    await waitFor(() => {
      const st = useMesh.getState();
      expect(st.connection.state).toBe("connected");
      expect(st.sessions).toHaveLength(1);
    });
    selectSession("p1");
    await waitFor(() => expect(useMesh.getState().timelines.p1?.loaded).toBe(true));
    expect(useMesh.getState().collabs.p1 ?? []).toHaveLength(0);

    // 1. 跨断线窗口（disconnected -> connected）：服务端新增首个子会话 c1，timelines.p1 保持 loaded=true，
    //    restoreSessionList 标脏后 readScope("sessions") 自动触发 get_collab_snapshot 补齐协作面板
    includeChild = true;
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "disconnected", reason: { code: "transport", detail: "lost" } },
    });
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 10 }),
    });
    await waitFor(() => expect(useMesh.getState().collabs.p1?.[0]?.child_id).toBe("c1"));
    expect(collabCalls).toBeGreaterThanOrEqual(1);

    // 2. 闪断期间预标 collabDirty 且重连跳过 list_sessions（skipSynced=true）时，onConnection 同样立即补拉
    const beforeCalls = collabCalls;
    useMesh.setState({ lastSeq: 10, collabs: {}, collabDirty: { p1: true } });
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "reconnecting", attempt: 1 },
    });
    h.emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A", { latestSeq: 10 }),
    });
    await waitFor(() => expect(collabCalls).toBeGreaterThan(beforeCalls));
    await waitFor(() => expect(useMesh.getState().collabs.p1?.[0]?.child_id).toBe("c1"));
  });

  it("P1-6: resumeQueue 校验 Hub 代际与队列序号水位，绝不覆盖在途到达的新搁置态或跨 Hub 状态", async () => {
    const gate1 = deferred<Reply>();
    const gate2 = deferred<Reply>();
    let callIdx = 0;
    const { bridge } = createTestBridge({
      invoke: async (_hubId, cmd) => {
        if (cmd.type === "resume_queue") {
          callIdx += 1;
          return callIdx === 1 ? gate1.promise : gate2.promise;
        }
        return { type: "ok" };
      },
    });
    setBridge(bridge);
    useMesh.setState({
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub A"),
    });

    // 1. 请求在途期间收到更新的 queue_updated(seq=15, held=true)，回包后不得误清 held
    setQueueHeld("s1", true, 10);
    expect(getQueueSeq("s1")).toBe(10);
    const p1 = resumeQueue("s1");
    ingest([
      env(15, "s1", {
        type: "queue_updated",
        held: true,
        queue: [{ id: "q1", text: "待发", images: [], queued_at: 1 }],
      }),
    ]);
    expect(getQueueSeq("s1")).toBe(15);
    gate1.resolve({ type: "ok" });
    expect(await p1).toBe(true);
    const { result: heldHook } = renderHook(() => useQueueHeld("s1"));
    expect(heldHook.current).toBe(true);

    // 2. 请求在途期间切 Hub（递增 epoch），旧回包返回 false 且不改动新代际 held
    const p2 = resumeQueue("s1");
    bumpHubEpoch();
    setQueueHeld("s1", true, 1);
    gate2.resolve({ type: "ok" });
    expect(await p2).toBe(false);
    expect(renderHook(() => useQueueHeld("s1")).result.current).toBe(true);
  });

  it("BACK_PRIORITY 优先级分发、切会话与冷启动重置 panelMaximized、窄屏 togglePanel 置 open=true", () => {
    // 1. BACK_PRIORITY 显式优先级排序 + 同优先级 LIFO
    const order: string[] = [];
    const offShell = registerBackHandler(() => {
      order.push("shell");
      return false;
    }, BACK_PRIORITY.shell);
    const offView1 = registerBackHandler(() => {
      order.push("view-1");
      return false;
    });
    const offModal = registerBackHandler(() => {
      order.push("modal");
      return false;
    }, BACK_PRIORITY.modal);
    const offView2 = registerBackHandler(() => {
      order.push("view-2");
      return true;
    }, BACK_PRIORITY.view);
    const offOverlay = registerBackHandler(() => {
      order.push("overlay");
      return false;
    }, BACK_PRIORITY.overlay);
    try {
      expect(dispatchBack()).toBe(true);
      expect(order).toEqual(["modal", "overlay", "view-2"]);
    } finally {
      offShell();
      offView1();
      offModal();
      offView2();
      offOverlay();
    }

    // 2. 桌面端 selectSession 切到不同会话时自动退出 panelMaximized；同会话重选保持不变
    const prevWidth = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { value: 1280, configurable: true });
    try {
      useMesh.setState({
        hubId: "hub-a",
        activeId: "s1",
        sessions: [sess("s1", "A"), sess("s2", "B")],
      });
      usePrefs.setState({ panelMaximized: true });
      selectSession("s1");
      expect(usePrefs.getState().panelMaximized).toBe(true);
      selectSession("s2");
      expect(usePrefs.getState().panelMaximized).toBe(false);
    } finally {
      Object.defineProperty(window, "innerWidth", { value: prevWidth, configurable: true });
    }

    // 3. prefs 持久化不写入 panelMaximized，且冷启动 merge 强制恢复为 false
    usePrefs.getState().set({ panelMaximized: true, panelExpanded: true });
    const rawSaved = JSON.parse(window.localStorage.getItem("meshagent.v4.prefs") ?? "{}") as {
      state?: Record<string, unknown>;
    };
    expect(rawSaved.state?.panelMaximized).toBeUndefined();
    window.localStorage.setItem(
      "meshagent.v4.prefs",
      JSON.stringify({ state: { ...rawSaved.state, panelMaximized: true }, version: 0 }),
    );
    void usePrefs.persist.rehydrate();
    // 跨标签 rehydrate 不得强制取消本标签页的工作区最大化（V50-765）。
    expect(usePrefs.getState().panelMaximized).toBe(true);
    expect(usePrefs.getState().panelExpanded).toBe(true);

    // 4. 窄屏 togglePanel(sessionId, true) 同步置 panels[sessionId].open = true
    togglePanel("s-narrow", true);
    expect(useMesh.getState().narrowView).toBe("panel");
    expect(useMesh.getState().panels["s-narrow"]?.open).toBe(true);
  });
});
