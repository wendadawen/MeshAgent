// 多端状态一致性：使用事件序列和可控回包精确制造分页、重连与订阅竞态。
import { afterEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import { MOCK_HUB_ID } from "../src/bridge/mockHub";
import type { BridgeEvent, HubConnectionState } from "../src/bridge/interface";
import { createTauriBridge } from "../src/bridge/tauri";
import type { CollabChild, Command, Event, ProviderKind, Reply } from "../src/protocol";
import { createAlertBatcher } from "../src/state/alertBatch";
import { childState, collabTurnKey, commitCollabSnapshot } from "../src/state/collabModel";
import {
  loadPending,
  refreshQuotas,
  setHubNetwork,
  toggleDelegatedModel,
} from "../src/state/hubActions";
import { getBridge, setBridge, bumpHubEpoch } from "../src/state/rpc";
import { ensureLoaded, loadEarlier } from "../src/state/sessionLoad";
import { useMesh } from "../src/state/store";
import {
  EMPTY_TIMELINE,
  foldEvents,
  prependOlderEvents,
  seedSessionStats,
} from "../src/state/timeline";
import { calcTurnLlmMs, calcTurnTiming } from "../src/state/timing";
import type { Alert, Timeline } from "../src/state/types";
import { createTestBridge, testConnectedState, testHub, testHubSettings } from "./fixtures/bridge";
import {
  testEnvelope,
  testQuestionEvent,
  testQuestionResolvedEvent,
  testTurnFinished,
} from "./fixtures/domain";

const ipc = vi.hoisted(() => ({ invoke: vi.fn(), listen: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: ipc.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: ipc.listen }));
const initial = useMesh.getState();
const originalBridge = getBridge();
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.resetAllMocks();
  setBridge(originalBridge);
  bumpHubEpoch();
  useMesh.setState(initial, true);
});
function gate<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}
const env = (seq: number, event: Event) => testEnvelope(seq, "s", event, seq * 500);
const start = env(1, { type: "turn_started", kind: "chat", turn_id: "t" });
const end = env(11, testTurnFinished("t", true, { duration_ms: 5000 }));
const text = (seq: number, body: string) => env(seq, { type: "text_delta", text: body });
const question = (seq: number, deferred = false) =>
  env(seq, testQuestionEvent("q", "s", { items: [], created_at: seq * 500, deferred }));
const answer = (seq: number) => env(seq, testQuestionResolvedEvent("q", { answer: "确认" }));
const tool = env(2, { type: "tool_started", call_id: "q", name: "Read", input_summary: "file" });
const rollback = (seq: number, channel: "text" | "thinking") =>
  env(seq, { type: "stream_rollback", channel, chars: 1 });
function turnOf(t: Timeline) {
  const turn = t.entries.find((e) => e.kind === "turn");
  if (!turn) throw new Error("缺少折叠回合");
  return turn;
}

describe("分页与整段折叠等价", () => {
  it("解决事件在中间页，原问题与同 ID 工具互不覆盖", () => {
    const history = [start, tool, question(3), answer(4), text(5, "完成"), end];
    const mid = prependOlderEvents(history.slice(3, 5), true, foldEvents([end]));
    const result = prependOlderEvents(history.slice(0, 3), false, mid);
    expect(turnOf(result).parts).toEqual(turnOf(foldEvents(history)).parts);
    expect(result.orphanDecisions).toBeUndefined();
  });
  it("异步提问晚于回合回答，不创建幽灵轮次", () => {
    const current = foldEvents([answer(12)]);
    expect(current.entries).toEqual([]);
    const result = prependOlderEvents([start, question(3, true), end], false, current);
    expect(result.open).toBeNull();
    expect(result.entries).toHaveLength(1);
    expect(turnOf(result).parts[0]).toMatchObject({ answer: "确认", cancelled: false });
  });
  it("相反通道的回滚按时间顺序重放，废稿不再参与首字延迟", () => {
    const old = [start, text(2, "甲"), env(3, { type: "thinking_delta", text: "🚀" })];
    const latest = [rollback(4, "thinking"), rollback(5, "text"), text(6, "乙"), end];
    const all = turnOf(foldEvents([...old, ...latest]));
    const stitched = turnOf(prependOlderEvents(old, false, foldEvents(latest)));
    expect(stitched.parts).toEqual(all.parts);
    expect(calcTurnTiming(stitched)).toEqual(calcTurnTiming(all));
    expect(stitched.timing?.streamChunks).toBe(1);
  });
  it("结束孤片不受权威轮数影响，合并后收尾旧工具与同步提问并保留重试正文", () => {
    const seeded = seedSessionStats(EMPTY_TIMELINE, {
      turn_count: 8,
      as_of_seq: 11,
      has_usage: false,
      total_usage: EMPTY_TIMELINE.totalUsage,
      context_history: [],
    });
    const finished = foldEvents([end], seeded);
    const older = [
      env(1, { type: "user_message", text: "指令", images: [] }),
      { ...start, seq: 2 },
      { ...tool, seq: 3 },
      question(4),
    ];
    const stitched = prependOlderEvents(older, false, finished);
    expect(stitched.turnCount).toBe(8);
    expect(turnOf(stitched)).toMatchObject({
      turnId: "t",
      durationMs: 5000,
      retry: { text: "指令" },
      parts: [{ ok: false }, { cancelled: true }],
    });
    expect(turnOf(foldEvents([text(8, "尾段"), end])).turnId).toBe("t");
  });
  it("快照、重叠区间和重复翻页不回退或重复记账", () => {
    const ctx = env(3, { type: "context_updated", used: 120, limit: 500, reset: "compact" });
    const events = [start, ctx, end];
    const base = foldEvents(events);
    const latest = seedSessionStats(base, {
      turn_count: 0,
      total_usage: EMPTY_TIMELINE.totalUsage,
      as_of_seq: 2,
      has_usage: false,
      context_history: [],
    });
    expect(latest).toBe(base);
    const joined = prependOlderEvents(events, false, foldEvents([ctx, end]));
    expect(prependOlderEvents(events, false, joined)).toMatchObject({
      turnCount: 1,
      contextCompactions: 1,
      contextHistory: base.contextHistory,
    });
  });
  it("压缩缺测清空旧水位，边界晚于测量时保留降幅，不误用后续轮次水位", () => {
    const old = [
      env(1, { type: "context_updated", used: 800, limit: 1000 }),
      env(2, { type: "turn_started", kind: "compact", turn_id: "t" }),
    ];
    const measured = env(3, { type: "context_updated", used: 100, limit: 1000 });
    const boundary = env(4, {
      type: "context_updated",
      used: 0,
      limit: 1000,
      measured: false,
      reset: "compact",
    });
    expect(foldEvents([...old, boundary, end]).context).toBeNull();
    expect(prependOlderEvents(old, false, foldEvents([boundary, end])).context).toBeNull();
    const stitched = prependOlderEvents(
      old,
      false,
      foldEvents([
        measured,
        boundary,
        end,
        env(12, { type: "context_updated", used: 230, limit: 1000 }),
      ]),
    );
    expect(stitched.entries[0]).toMatchObject({ kind: "note", text: "上下文已压缩 · 800 → 100" });
    expect(stitched.context).toBe(230);
  });
  it("异步问题不抵扣工具耗时；连续批次不修改先前快照", () => {
    const first = foldEvents([start, tool, question(3, true)]);
    const latest = foldEvents(
      [
        env(8, { type: "tool_finished", call_id: "q", ok: true, output_summary: "ok" }),
        answer(10),
        end,
      ],
      first,
    );
    expect(calcTurnLlmMs(turnOf(latest))).toBe(2000);
    expect(turnOf(first).parts[0]).toMatchObject({ ok: null });
    expect(turnOf(first).parts[1]).toMatchObject({ answer: null });
    expect(first.lastSeq).toBe(3);
  });
});

it("协作终态快照作废完成页及在途页，迟到待审批状态不能复活已结束轮次", () => {
  const child: CollabChild = {
    child_id: "c",
    title: "子",
    provider: "codex",
    model: "m",
    status: "running",
    archived: false,
    active_bg_tasks: 0,
    turns: [
      {
        parent_id: "p",
        child_id: "c",
        turn_id: "t",
        round: 1,
        status: "running",
        start_seq: 1,
        end_seq: null,
        created_at: 1,
        summary: null,
        error: null,
        handled_at: null,
        finished_at: null,
      },
    ],
  };
  const done: CollabChild = {
    ...child,
    status: "idle",
    turns: [{ ...child.turns[0]!, status: "done", end_seq: 11 }],
  };
  const key = collabTurnKey("h", "p", "c", "t");
  for (const loading of [false, true]) {
    const { collabTurnEvents } = commitCollabSnapshot("h", [child], [done], {
      [key]: { events: [start], hasMore: false, loading, loaded: !loading, error: null },
    });
    expect(collabTurnEvents[key]?.loaded).toBe(false);
    expect(Boolean(collabTurnEvents[key]?.stale)).toBe(loading);
  }
  const stale = commitCollabSnapshot("h", [done], [{ ...child, status: "waiting_approval" }], {});
  expect(childState(stale.collab[0]!)).toBe("done");
});

it("离开再回来只提醒一次补齐中的未决请求，归档仍能抵消", () => {
  const alert: Alert = {
    kind: "question",
    title: "s",
    away: true,
    error: null,
    target: { kind: "question", hubId: "h", sessionId: "s", requestId: "q" },
  };
  const b = createAlertBatcher();
  b.onConnected("h", 3, true);
  expect(b.processBatch("h", [question(1, true)], [alert])).toEqual([]);
  b.leaveHub("h");
  b.onConnected("h", 3, true);
  expect(b.processBatch("h", [question(1, true), text(3, "ok")], [alert])).toEqual([alert]);
  expect(b.flushCatchup("h")).toEqual([]);
  b.clearHub("h");
  b.onConnected("h", 3, true);
  const session = makeSession({
    id: "s",
    title: "s",
    archived: true,
    provider: "codex",
    model: "m",
  });
  expect(
    b.processBatch(
      "h",
      [question(1, true), { ...env(3, { type: "session_updated", session }), session_id: null }],
      [alert],
    ),
  ).toEqual([]);
});

function connect(overrides: Parameters<typeof createTestBridge>[0]) {
  setBridge(createTestBridge(overrides).bridge);
  useMesh.setState({
    hubId: "h",
    connection: testConnectedState("h", "Hub"),
    idleMinutes: 30,
    hubs: [testHub("h", "Hub")],
  });
}
it("新单厂商回包先抵达时，旧全量只更新其余厂商", async () => {
  const all = gate<Reply>();
  const quota = (provider: ProviderKind, plan_label: string) => ({
    provider,
    plan_label,
    buckets: [],
    logged_in: true,
  });
  connect({
    invoke: async (_, cmd) =>
      cmd.type === "probe_provider_quotas" && cmd.provider
        ? { type: "quotas", quotas: [quota(cmd.provider, "新")] }
        : all.promise,
  });
  const previous = refreshQuotas();
  await refreshQuotas("codex");
  all.resolve({ type: "quotas", quotas: [quota("codex", "旧"), quota("claude", "保留")] });
  await previous;
  expect(useMesh.getState().quotas).toEqual(
    expect.arrayContaining([quota("codex", "新"), quota("claude", "保留")]),
  );
});
it("待决汇总一次获取运行中、等待中和异步未决项，不再分会话读取历史", async () => {
  const calls: Command[] = [];
  connect({
    invoke: async (_, cmd) => {
      calls.push(cmd);
      return {
        type: "pending",
        approvals: [
          {
            id: "a1",
            session_id: "w",
            created_at: 10,
            tool_name: "工具",
            summary: "确认",
            detail: null,
          },
        ],
        questions: [
          {
            id: "q1",
            session_id: "s",
            created_at: 11,
            items: [],
            deferred: true,
            awaiting_parent: false,
          },
          {
            id: "q2",
            session_id: "r",
            created_at: 12,
            items: [],
            deferred: false,
            awaiting_parent: true,
          },
        ],
      };
    },
  });
  const sample = (id: string) => makeSession({ id, title: id, model: "m", provider: "codex" });
  useMesh.setState({
    sessions: [
      { ...sample("r"), status: "running" },
      { ...sample("w"), status: "waiting_approval" },
      sample("s"),
      sample("idle"),
      { ...sample("a"), archived: true, status: "running" },
    ],
    timelines: { s: foldEvents([start, question(4, true), end]) },
  });
  expect((await loadPending()).map((item) => [item.sessionId, item.id])).toEqual([
    ["s", "q1"],
    ["w", "a1"],
  ]);
  expect(calls).toEqual([{ type: "list_pending" }]);
});
it("授权修改从刚读取的 Hub 快照重建，不带回旧表中已撤销的授权", async () => {
  const settings = testHubSettings("Hub", { delegated_models: { claude: ["远端"] } });
  let submitted: unknown;
  connect({
    invoke: async (_, cmd) => {
      if (cmd.type === "update_hub_settings") submitted = cmd.delegated_models;
      return { type: "hub_settings", ...settings };
    },
  });
  useMesh.setState({ delegatedModels: { agy: ["已撤销"] } });
  expect(await toggleDelegatedModel("codex", "m")).toBe(true);
  expect(submitted).toEqual({ claude: ["远端"], codex: ["m"] });
});
it("网络设置明确返回保存结果", async () => {
  connect({
    updateHubNetwork: async () => {
      throw { code: "invalid_input", detail: "无效" };
    },
  });
  expect(await setHubNetwork({ networkMode: "auto" })).toBe(false);
  connect({});
  expect(await setHubNetwork({})).toBe(true);
});
it("监听就绪前的连接已被取消，不得迟发旧 connect", async () => {
  const ready = gate<() => void>();
  ipc.listen.mockReturnValue(ready.promise);
  const bridge = createTauriBridge();
  const off = bridge.subscribe(() => {});
  const pending = bridge.connect("h");
  await bridge.disconnect("h");
  ready.resolve(() => {});
  await pending;
  expect(ipc.invoke.mock.calls.map((c) => c[0])).toEqual(["mesh_disconnect"]);
  off();
});
it("多 Hub 保活对账等待慢连接期间不能复活已断开的快照", async () => {
  const host = { startKeepAlive: vi.fn(), stopKeepAlive: vi.fn() };
  vi.stubGlobal("MeshAndroidBridge", {
    postMessage(raw: string) {
      const msg = JSON.parse(raw) as { method: string; args?: { title?: string; text?: string } };
      if (msg.method === "startKeepAlive") host.startKeepAlive(msg.args?.title, msg.args?.text);
      else if (msg.method === "stopKeepAlive") host.stopKeepAlive();
    },
  });
  const slow = gate<HubConnectionState>();
  const queried = gate<void>();
  let emit!: (event: { payload: BridgeEvent }) => void;
  ipc.listen.mockImplementation(async (_, cb) => {
    emit = cb;
    return () => {};
  });
  ipc.invoke.mockImplementation(async (name: string, args: { hubId: string }) => {
    if (name === "mesh_list_hubs") return [testHub("a", "A"), testHub("b", "B")];
    if (args.hubId === "a") return testConnectedState("a", "A");
    queried.resolve();
    return slow.promise;
  });
  const off = createTauriBridge().subscribe(() => {});
  await queried.promise;
  await Promise.resolve();
  emit({
    payload: {
      kind: "state_changed",
      hubId: "a",
      connection: { state: "disconnected", reason: null },
    },
  });
  slow.resolve({ state: "disconnected", reason: null });
  await vi.waitFor(() => expect(host.stopKeepAlive).toHaveBeenCalledTimes(2));
  expect(host.startKeepAlive).not.toHaveBeenCalled();
  off();
});

async function bootMock() {
  const bridge = createMockBridge();
  await bridge.pairHub("ma1-mock-first");
  await bridge.connect(MOCK_HUB_ID);
  return (cmd: Command) => bridge.invoke(MOCK_HUB_ID, cmd);
}
it("Mock 可恢复真实待决，拒绝错号和错类型，按开轮模型和扣等候时间记账", async () => {
  vi.useFakeTimers();
  const call = await bootMock();
  const session_id = "s-codex";
  const detail = async () => {
    const reply = await call({ type: "get_session", session_id, limit: 100 });
    if (reply.type !== "session_detail") throw new Error("会话响应错误");
    return reply;
  };
  await call({
    type: "set_session_model",
    session_id,
    model: "old",
    effort: "high",
    thinking: true,
    fast: true,
    context_tier: "1m",
  });
  await call({ type: "send_message", session_id, text: "问我", steer: false, images: [] });
  await vi.runAllTimersAsync();
  const approval_id = (await detail()).pending_approvals[0]!.id;
  const answer = [{ item_id: "q-0", option_ids: [], text: "确定" }];
  const respond = (question_id: string) =>
    call({ type: "respond_question", session_id, question_id, answer });
  await expect(respond(approval_id)).rejects.toMatchObject({ code: "not_found" });
  await expect(
    call({ type: "respond_approval", session_id, approval_id: "错号", decision: "allow" }),
  ).rejects.toMatchObject({ code: "not_found" });
  await vi.advanceTimersByTimeAsync(5000);
  await call({ type: "respond_approval", session_id, approval_id, decision: "allow" });
  await vi.runAllTimersAsync();
  const question_id = (await detail()).pending_questions[0]!.id;
  await call({
    type: "set_session_model",
    session_id,
    model: "new",
    effort: null,
    thinking: false,
    fast: false,
  });
  await respond(question_id);
  await vi.runAllTimersAsync();
  const result = await detail();
  expect(result.pending_questions).toEqual([]);
  const last = result.events.filter((e) => e.event.type === "turn_finished").at(-1)?.event;
  expect(last).toMatchObject({ wait_ms: 5000, model: "old · 1m · high · thinking · fast" });
  if (last?.type === "turn_finished") expect(last.duration_ms).toBeLessThan(5000);
});
it("Mock 压缩边界、配置校验、K/M 规范化和 UTF-8 文件大小对齐", async () => {
  const call = await bootMock();
  const session_id = "s-agy";
  const patch = {
    type: "update_hub_settings",
    name: null,
    idle_minutes: null,
    relay_url: null,
  } as const;
  await expect(call({ ...patch, auto_compact: { codex: "900K" } })).resolves.toMatchObject({
    auto_compact: { codex: "900000" },
  });
  for (const data of [
    { name: "x".repeat(33) },
    { idle_minutes: 1441 },
    { auto_compact: { agy: "85%" } },
    { auto_compact: { claude: "90K" } },
    { relay_url: "https://invalid" },
  ])
    await expect(call({ ...patch, ...data })).rejects.toMatchObject({ code: "invalid_input" });
  await call({ type: "compact_session", session_id });
  const detail = await call({ type: "get_session", session_id, limit: 5 });
  if (detail.type !== "session_detail") throw new Error("缺少会话详情");
  expect(foldEvents(detail.events).contextCompactions).toBe(1);
  const path = "README.md";
  const file = await call({ type: "workspace_read_file", path, session_id });
  const listing = await call({ type: "workspace_list_files", path: null, session_id });
  const chunk = await call({
    type: "workspace_read_file_chunk",
    path,
    session_id,
    offset: 0,
    revision: null,
  });
  if (
    file.type !== "workspace_file" ||
    listing.type !== "workspace_files" ||
    chunk.type !== "file_chunk"
  )
    throw new Error("缺少文件");
  expect([file.size, listing.entries.find((e) => e.path === path)?.size]).toEqual([
    chunk.size,
    chunk.size,
  ]);
});

it("foldEvents 跳过协作事件且 loadEarlier 遇纯协作页推进游标保留 hasMore", async () => {
  const collab = (seq: number) =>
    env(seq, {
      type: "collab_turn_updated",
      turn: {
        parent_id: "s",
        child_id: "c",
        turn_id: `ct-${seq}`,
        round: 1,
        status: "done",
        start_seq: 1,
        end_seq: 2,
        created_at: seq * 500,
        summary: null,
        error: null,
        handled_at: null,
        finished_at: seq * 500,
      },
    });
  const user = (seq: number, body: string) =>
    env(seq, { type: "user_message", text: body, images: [] });
  expect(foldEvents([collab(5)])).toBe(EMPTY_TIMELINE);
  const mixed = foldEvents([collab(1), user(2, "hi"), collab(3)]);
  expect(mixed).toMatchObject({ firstSeq: 2, lastSeq: 2 });
  expect(mixed.entries).toHaveLength(1);
  let call = 0;
  connect({
    invoke: async (_, cmd) => {
      if (cmd.type !== "get_session_history") throw new Error("预期历史分页请求");
      call += 1;
      return call === 1
        ? { type: "session_history_page", events: [collab(15), collab(12)], has_more: true }
        : {
            type: "session_history_page",
            events: [user(0, "bad"), user(25, "dup"), collab(10), user(8, "old")],
            has_more: false,
          };
    },
  });
  useMesh.setState({
    timelines: { s: { ...foldEvents([user(20, "now")]), loaded: true, hasMore: true } },
  });
  await loadEarlier("s");
  expect(useMesh.getState().timelines.s).toMatchObject({
    firstSeq: 12,
    hasMore: true,
    loadingMore: false,
  });
  await loadEarlier("s");
  const finalTl = useMesh.getState().timelines.s!;
  expect(finalTl).toMatchObject({ firstSeq: 8, hasMore: false, loadingMore: false });
  expect(finalTl.entries.map((e) => (e.kind === "user" ? e.text : ""))).toEqual(["old", "now"]);
  // 首屏纯协作事件且 has_more=true 时以最小协作 seq 兜底，不永久截断历史
  connect({
    invoke: async () => ({
      type: "session_detail",
      session: makeSession({ id: "s2", title: "s2", provider: "codex", model: "m" }),
      events: [collab(18), collab(12)],
      has_more: true,
      pending_approvals: [],
      pending_questions: [],
      queue: [],
      queue_held: false,
      stats: {
        turn_count: 0,
        as_of_seq: 18,
        has_usage: false,
        total_usage: EMPTY_TIMELINE.totalUsage,
        context_history: [],
      },
    }),
  });
  await ensureLoaded("s2");
  expect(useMesh.getState().timelines.s2).toMatchObject({
    firstSeq: 12,
    hasMore: true,
    entries: [],
  });
});
