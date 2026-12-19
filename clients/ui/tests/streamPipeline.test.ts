// 原生微批、会话索引和协作重试的顺序及生命周期回归。
import { afterEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { Event, Reply } from "../src/protocol";
import { clearCollabRefreshes } from "../src/state/collabRefresh";
import {
  loadCollabTurnEvents,
  collabTurnKey,
  refreshCollabIfDirty,
} from "../src/state/collaboration";
import { startConnection } from "../src/state/connection";
import { ensureLoaded, selectSession } from "../src/state/actions";
import { clearHubFlights, refreshHub, syncHubScopes } from "../src/state/hubSync";
import { pruneTimelines, trackPage } from "../src/state/timelineCache";
import { bumpHubEpoch, currentHubEpoch, getBridge, setBridge } from "../src/state/rpc";
import { sessionById, sessionGroups } from "../src/state/selectors";
import { ingest, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { onWorkspaceEvent } from "../src/state/workspaceEvents";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";
import { testEnvelope } from "./fixtures/domain";

const initial = useMesh.getState();
const original = getBridge();
const parent = makeSession({ id: "p", title: "父", provider: "codex", model: "m", updated_at: 20 });
const sibling = makeSession({
  id: "s",
  title: "另一条",
  provider: "codex",
  model: "m",
  updated_at: 15,
});
const env = (seq: number, event: Event, sid = "p") => testEnvelope(seq, sid, event, 10 * seq);
const text = (seq: number, body: string) => env(seq, { type: "text_delta", text: body });
const stop: Array<() => void> = [];
afterEach(() => {
  for (const off of stop.splice(0)) off();
  clearCollabRefreshes();
  clearHubFlights();
  vi.unstubAllGlobals();
  vi.useRealTimers();
  setBridge(original);
  bumpHubEpoch();
  useMesh.setState(initial, true);
});

it("原生微批即时提交一次，保留旧单件、回滚和跨 Hub 屏障；画面不触发 Store", () => {
  vi.useFakeTimers();
  const { bridge, emit } = createTestBridge();
  stop.push(startConnection(bridge));
  useMesh.setState({
    hubId: "h",
    activeId: "p",
    mode: "chat",
    narrowView: "chat",
    timelines: { p: { ...EMPTY_TIMELINE, loaded: true } },
  });
  const changed = vi.fn();
  stop.push(useMesh.subscribe(changed));
  emit({ kind: "envelope", hubId: "h", envelope: text(1, "甲乙") });
  emit({ kind: "envelope_batch", hubId: "other", envelopes: [text(8, "串台")] });
  expect(changed).not.toHaveBeenCalled();
  emit({
    kind: "envelope_batch",
    hubId: "h",
    envelopes: [env(2, { type: "stream_rollback", channel: "text", chars: 1 }), text(3, "丙")],
  });
  expect(changed).toHaveBeenCalledTimes(1);
  expect(useMesh.getState().timelines.p?.entries[0]).toMatchObject({ parts: [{ text: "甲丙" }] });
  const workspace: string[] = [];
  stop.push(onWorkspaceEvent((e) => workspace.push(e.event.type)));
  for (const event of [
    {
      type: "web_screencast_frame",
      tab_id: "a",
      target_url: "",
      title: "",
      width: 1,
      height: 1,
      image_base64: "abc",
    },
    { type: "web_preview_failed", tab_id: "a", detail: "结束" },
    { type: "web_targets_changed", owner_id: "p", active_target_id: null },
  ] as const)
    emit({ kind: "envelope", hubId: "h", envelope: env(0, event) });
  expect(workspace).toEqual(["web_screencast_frame", "web_preview_failed", "web_targets_changed"]);
  vi.advanceTimersByTime(32);
  expect(changed).toHaveBeenCalledTimes(1);
});

it("同值快照和相同水位复用列表与索引，变化时只换命中项，排序使用最终水位", () => {
  const sessions = [parent, sibling];
  useMesh.setState({ sessions });
  const groups = sessionGroups(sessions);
  ingest([
    env(1, { type: "session_updated", session: { ...parent } }),
    env(2, {
      type: "context_updated",
      used: parent.context_used ?? 0,
      limit: parent.context_limit,
      measured: false,
    }),
  ]);
  expect(useMesh.getState().sessions).toBe(sessions);
  expect(sessionGroups(useMesh.getState().sessions)).toBe(groups);
  ingest([
    env(3, { type: "session_updated", session: { ...sibling, updated_at: 40, unread: true } }, "s"),
    env(4, { type: "session_updated", session: { ...sibling, updated_at: 35 } }, "s"),
  ]);
  const next = useMesh.getState().sessions;
  expect(next[0]).toMatchObject({ id: "s", unread: true, updated_at: 40 });
  expect(next[1]).toBe(parent);
  expect(sessionById(next, "s")).toBe(next[0]);
  expect(sessionById(sessions, "s")).toBe(sibling);
  expect(sessions).toEqual([parent, sibling]);
});

it("同批创建、忙闲切换与归档依次生效，通知只看当时状态", () => {
  const child = { ...sibling, parent_id: "p", status: "running" as const };
  useMesh.setState({
    sessions: [parent],
    hubId: "h",
    queues: { s: [{ id: "m", text: "队列", images: [], queued_at: 1 }] },
  });
  const done: Event = {
    type: "turn_finished",
    turn_id: "t",
    ok: true,
    interrupted: false,
    usage: null,
    provider: null,
    model: null,
    error: null,
    wait_ms: 0,
    duration_ms: 1,
  };
  const alerts = ingest([
    env(1, { type: "session_updated", session: child }, "s"),
    env(2, done),
    env(3, { type: "session_updated", session: { ...child, archived: true } }, "s"),
    env(4, { ...done, turn_id: "t2" }),
    env(5, { type: "session_updated", session: child }, "s"),
    env(6, { ...done, turn_id: "t3" }),
  ]);
  expect(alerts.map((a) => a.target?.turnId)).toEqual(["t2"]);
  expect(useMesh.getState().queues.s).toBeUndefined();
  expect(useMesh.getState().sessions).toHaveLength(2);
  expect(sessionGroups(useMesh.getState().sessions).busyParents.has("p")).toBe(true);
});

it("协作补取失败按指数退避，重复调用不会绕过，切代际取消迟到重试", async () => {
  vi.useFakeTimers();
  const invoke = vi.fn(async (): Promise<Reply> => {
    throw new Error("暂不可用");
  });
  setBridge(createTestBridge({ invoke }).bridge);
  useMesh.setState({
    hubId: "h",
    activeId: "p",
    connection: testConnectedState("h", "主机"),
    collabDirty: { p: true },
  });
  await refreshCollabIfDirty("p");
  await refreshCollabIfDirty("p");
  await vi.advanceTimersByTimeAsync(499);
  expect(invoke).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(1);
  expect(invoke).toHaveBeenCalledTimes(2);
  await vi.advanceTimersByTimeAsync(999);
  expect(invoke).toHaveBeenCalledTimes(2);
  await vi.advanceTimersByTimeAsync(1);
  expect(invoke).toHaveBeenCalledTimes(3);
  bumpHubEpoch();
  await vi.advanceTimersByTimeAsync(10_000);
  expect(invoke).toHaveBeenCalledTimes(3);
});

function liveSetup() {
  useMesh.setState({
    hubId: "h",
    sessions: [parent, sibling],
    activeId: "p",
    mode: "chat",
    narrowView: "chat",
    connection: testConnectedState("h", "主机"),
    timelines: { p: { ...EMPTY_TIMELINE, loaded: true }, s: { ...EMPTY_TIMELINE, loaded: true } },
  });
}

it("后台只记增量和提醒，通知直接切换也能按序补折一次，不重报已处理提醒", () => {
  liveSetup();
  const tl = useMesh.getState().timelines.s;
  const version = useMesh.getState().pendingVersion;
  const events = [
    env(1, { type: "turn_started", turn_id: "t", kind: "chat" }, "s"),
    env(2, { type: "text_delta", text: "前🚀" }, "s"),
    env(3, { type: "stream_rollback", channel: "text", chars: 1 }, "s"),
    env(4, { type: "text_delta", text: "后" }, "s"),
    env(
      5,
      {
        type: "question_requested",
        request: {
          id: "q",
          session_id: "s",
          created_at: 50,
          items: [],
          awaiting_parent: false,
          deferred: true,
        },
      },
      "s",
    ),
  ];
  const alerts = ingest(events);
  expect(alerts.map((a) => a.kind)).toEqual(["question"]);
  expect(useMesh.getState().timelines.s).toBe(tl);
  expect(useMesh.getState().runStartedAt.s).toBe(10);
  expect(useMesh.getState().pendingVersion).toBe(version + 1);
  useMesh.setState({
    activeId: "s",
    notificationTarget: { id: 1, hubId: "h", sessionId: "s", kind: "question", requestId: "q" },
  });
  const restored = useMesh.getState().timelines.s;
  expect(restored).toEqual(foldEvents(events, tl));
  expect(restored?.entries[0]).toMatchObject({
    parts: [{ text: "前后" }, { kind: "question", id: "q" }],
  });
  useMesh.setState({ mode: "settings" });
  useMesh.setState({ mode: "chat" });
  expect(useMesh.getState().timelines.s).toBe(restored);
  expect(useMesh.getState().pendingVersion).toBe(version + 1);
});

it("窄屏列表与设置页不热折叠，首次返回一次补齐；切 Hub 不带回旧队列", () => {
  vi.stubGlobal("matchMedia", () => ({ matches: true }));
  liveSetup();
  const tl = useMesh.getState().timelines.p;
  useMesh.setState({ narrowView: "list" });
  ingest([text(1, "列表")]);
  useMesh.setState({ mode: "settings", narrowView: "chat" });
  ingest([text(2, "设置")]);
  expect(useMesh.getState().timelines.p).toBe(tl);
  useMesh.setState({ mode: "chat" });
  expect(useMesh.getState().timelines.p?.entries[0]).toMatchObject({
    parts: [{ text: "列表设置" }],
  });
  ingest([env(3, { type: "text_delta", text: "旧 Hub" }, "s")]);
  useMesh.setState({
    hubId: "other",
    activeId: "s",
    timelines: { s: { ...EMPTY_TIMELINE, loaded: true } },
  });
  expect(useMesh.getState().timelines.s?.lastSeq).toBe(0);
});

it("超限时保留活跃快照，回到会话只重载一次，不能在缺口后继续折叠", async () => {
  liveSetup();
  const invoke = vi.fn(async (): Promise<Reply> => ({
    type: "session_detail",
    session: parent,
    queue: [],
    has_more: false,
    events: [text(300, "权威内容")],
    pending_approvals: [],
    pending_questions: [],
  }));
  setBridge(createTestBridge({ invoke }).bridge);
  const old = useMesh.getState().timelines.p;
  useMesh.setState({ mode: "settings" });
  ingest(Array.from({ length: 280 }, (_, i) => text(i + 1, "增量")));
  // 溢出后立即标 loaded=false（保留原 entries 供界面展示），避免后台读取方把有缺口时间线误当已完整加载。
  expect(useMesh.getState().timelines.p?.entries).toBe(old?.entries);
  expect(useMesh.getState().timelines.p?.loaded).toBe(false);
  useMesh.setState({ mode: "chat" });
  expect(useMesh.getState().timelines.p?.loaded).toBe(false);
  await Promise.all([ensureLoaded("p"), ensureLoaded("p")]);
  expect(invoke).toHaveBeenCalledTimes(1);
  expect(useMesh.getState().timelines.p?.entries[0]).toMatchObject({
    parts: [{ text: "权威内容" }],
  });
});

it("缓存命中也提升最近访问顺序，24 份满后淘汰最久未访问者", async () => {
  liveSetup();
  useMesh.setState({ timelines: {} });
  setBridge(
    createTestBridge({
      invoke: async (_, cmd) => {
        if (cmd.type !== "get_session") throw Error("不应请求其他资源");
        return {
          type: "session_detail",
          session: { ...parent, id: cmd.session_id },
          events: [],
          queue: [],
          pending_questions: [],
          pending_approvals: [],
          has_more: false,
        };
      },
    }).bridge,
  );
  for (let i = 0; i < 24; i++) await ensureLoaded(`s${i}`);
  selectSession("s0");
  useMesh.setState({ activeId: "s2" });
  await ensureLoaded("s24");
  const timelines = useMesh.getState().timelines;
  expect(Object.keys(timelines)).toHaveLength(24);
  expect(timelines.s0?.loaded).toBe(true);
  expect(timelines.s1).toBeUndefined();
  expect(timelines.s2?.loaded).toBe(true);
});

it("事件量与估算字节分别触发 LRU，活跃会话不因大图被淘汰", () => {
  liveSetup();
  const timelines = useMesh.getState().timelines;
  trackPage("p", Array(24_001).fill(text(1, "a")), true);
  trackPage("s", [text(1, "b")], true);
  expect(Object.keys(pruneTimelines(timelines, "p"))).toEqual(["p"]);
  trackPage("p", [text(1, "a".repeat(25 * 1024 * 1024))], true);
  trackPage("s", [text(1, "b")], true);
  expect(Object.keys(pruneTimelines(timelines, "p"))).toEqual(["p"]);
});

it("协作页只合并游标后的事件，跨页回滚等价于全量折叠且缓存快照不可变", async () => {
  liveSetup();
  const first = [text(1, "甲🚀"), text(2, "乙")];
  const rollback = env(3, { type: "stream_rollback", channel: "text", chars: 2 });
  const extra = [text(4, "丙"), rollback, rollback, first[1]!];
  const commands: number[] = [];
  setBridge(
    createTestBridge({
      invoke: async (_, cmd) => {
        if (cmd.type !== "get_collab_turn_events") throw Error("命令错误");
        commands.push(cmd.after_seq ?? 0);
        return {
          type: "collab_turn_events",
          events: cmd.after_seq ? extra : first,
          has_more: !cmd.after_seq,
        };
      },
    }).bridge,
  );
  const key = collabTurnKey("h", "root", "p", "turn");
  await loadCollabTurnEvents("root", "p", "turn");
  const firstPage = useMesh.getState().collabTurnEvents[key]!.events;
  const old = foldEvents(firstPage);
  await loadCollabTurnEvents("root", "p", "turn", { more: true });
  const events = useMesh.getState().collabTurnEvents[key]!.events;
  expect(commands).toEqual([0, 2]);
  expect(events.map((e) => e.seq)).toEqual([1, 2, 3, 4]);
  expect(foldEvents(events)).toBe(foldEvents(events));
  expect(foldEvents(events)).toEqual(foldEvents([...events]));
  expect(foldEvents(events).entries[0]).toMatchObject({ parts: [{ text: "甲丙" }] });
  expect(old.entries[0]).toMatchObject({ parts: [{ text: "甲🚀乙" }] });
});

it("links 与 mcps 同批只拉一次，反复失效合并成一次尾刷且旧代际不提交", async () => {
  liveSetup();
  let release!: () => void;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  const calls: string[] = [];
  setBridge(
    createTestBridge({
      invoke: async (_, cmd) => {
        calls.push(cmd.type);
        await gate;
        return cmd.type === "list_links"
          ? { type: "links", links: [] }
          : { type: "external_mcps", servers: [] };
      },
    }).bridge,
  );
  const epoch = currentHubEpoch();
  const requests = Array.from({ length: 10 }, () =>
    syncHubScopes(new Set(["links", "mcps"]), epoch),
  );
  expect(calls).toEqual(["list_links", "list_external_mcps"]);
  release();
  await Promise.all(requests);
  expect(calls).toEqual(["list_links", "list_external_mcps", "list_links", "list_external_mcps"]);
  bumpHubEpoch();
  await syncHubScopes(new Set(["links"]), epoch);
  expect(calls).toHaveLength(4);
});

it("连续漏帧只替换首次失效的旧请求，同轮恢复最多合并一次尾刷", async () => {
  liveSetup();
  let release!: () => void;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  const calls: string[] = [];
  setBridge(
    createTestBridge({
      invoke: async (_, cmd) => {
        calls.push(cmd.type);
        await gate;
        if (cmd.type === "list_sessions") return { type: "sessions", sessions: [parent] };
        return { type: "ok" };
      },
    }).bridge,
  );
  const initial = refreshHub();
  const requests = Array.from({ length: 8 }, () => refreshHub(true));
  const n = (kind: string) => calls.filter((x) => x === kind).length;
  expect(n("list_sessions")).toBe(2);
  release();
  await Promise.all([initial, ...requests]);
  for (const type of [
    "list_sessions",
    "list_external_mcps",
    "list_links",
    "list_providers",
    "get_hub_settings",
  ])
    expect(n(type)).toBe(3);
});
