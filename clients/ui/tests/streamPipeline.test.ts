// 原生微批、会话索引和协作重试的顺序及生命周期回归。
import { afterEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { Event, Reply } from "../src/protocol";
import { clearCollabRefreshes } from "../src/state/collabRefresh";
import { loadCollabTurnEvents } from "../src/state/collaboration";
import { collabTurnKey } from "../src/state/collabModel";
import { refreshCollabIfDirty } from "../src/state/collabRefresh";
import { startConnection } from "../src/state/connection";
import { ensureLoaded, selectSession } from "../src/state/actions";
import { clearHubFlights, refreshHub, syncHubScopes } from "../src/state/hubSync";
import { bindHubFocusSync } from "../src/state/focusSync";
import { pruneTimelines } from "../src/state/timelineCache";
import type { Timeline } from "../src/state/types";
import { bumpHubEpoch, currentHubEpoch, getBridge, setBridge } from "../src/state/rpc";
import { sessionById, sessionGroups } from "../src/state/sessionIndex";
import { ingest, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { onWorkspaceEvent } from "../src/state/workspaceEvents";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";
import { testDetail, testQuestionEvent, testTurnFinished } from "./fixtures/domain";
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
  emit({ kind: "envelope", hubId: "h", envelope: env(0, { type: "bg_tasks_changed" }) });
  expect(workspace).toEqual(["bg_tasks_changed"]);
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

it("同一毫秒内从运行切到完成时保留新未读，已读后旧快照不复活", () => {
  const done = { ...sibling, status: "idle" as const, unread: true };
  const read = { ...done, unread: false };
  const running = { ...read, status: "running" as const };
  useMesh.setState({ sessions: [running] });
  const update = (seq: number, session: typeof done) =>
    env(seq, { type: "session_updated", session }, "s");
  ingest([update(1, done)]);
  expect(useMesh.getState().sessions[0]?.unread).toBe(true);
  ingest([update(2, read), update(3, done)]);
  expect(useMesh.getState().sessions[0]?.unread).toBe(false);
});

it("同批创建、忙闲切换与归档依次生效，通知只看当时状态", () => {
  const child = { ...sibling, parent_id: "p", status: "running" as const };
  useMesh.setState({
    sessions: [parent],
    hubId: "h",
    queues: { s: [{ id: "m", text: "队列", images: [] }] },
  });
  const done: Event = testTurnFinished("t", true, { duration_ms: 1 });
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

it("没订阅正文的会话开始新一轮：提醒照发，旧内容留着显示，只等打开时重拉", () => {
  liveSetup();
  const invoke = vi.fn(async (): Promise<Reply> => ({ type: "focused", seq: 0 }));
  stop.push(bindHubFocusSync(createTestBridge({ invoke }).bridge));
  const before = useMesh.getState().timelines;
  const version = useMesh.getState().pendingVersion;
  const alerts = ingest([
    env(1, { type: "turn_started", turn_id: "t", kind: "chat" }, "s"),
    env(2, testQuestionEvent("q", "s", { created_at: 50, items: [], deferred: true }), "s"),
  ]);
  expect(alerts.map((a) => a.kind)).toEqual(["question"]);
  expect(useMesh.getState().timelines.p).toBe(before.p);
  expect(useMesh.getState().timelines.s).toMatchObject({ loaded: false, lastSeq: 0 });
  expect(useMesh.getState().runStartedAt.s).toBe(10);
  expect(useMesh.getState().pendingVersion).toBe(version + 1);
});

it("缓存命中也提升最近访问顺序，24 份满后淘汰最久未访问者", async () => {
  liveSetup();
  useMesh.setState({ timelines: {} });
  setBridge(
    createTestBridge({
      invoke: async (_, cmd) => {
        if (cmd.type !== "get_session") throw Error("不应请求其他资源");
        return testDetail({ ...parent, id: cmd.session_id });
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

it("总体积超限时淘汰最久没打开的会话，正在看的会话不因大图被淘汰", () => {
  const big = (key: string): Timeline => ({
    ...EMPTY_TIMELINE,
    loaded: true,
    entries: [{ kind: "user", key, ts: 1, text: "a".repeat(25 * 1024 * 1024), images: [] }],
  });
  const timelines = { p: big("u1"), s: { ...EMPTY_TIMELINE, loaded: true } };
  expect(Object.keys(pruneTimelines(timelines, "p"))).toEqual(["p"]);
  expect(pruneTimelines({ s: timelines.s }, "p")).toEqual({ s: timelines.s });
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
