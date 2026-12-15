// 原生微批、会话索引和协作重试的顺序及生命周期回归。
import { afterEach, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { Event, EventEnvelope, Reply } from "../src/protocol";
import { clearCollabRefreshes } from "../src/state/collabRefresh";
import { refreshCollabIfDirty } from "../src/state/collaboration";
import { startConnection } from "../src/state/connection";
import { bumpHubEpoch, getBridge, setBridge } from "../src/state/rpc";
import { sessionById, sessionGroups } from "../src/state/selectors";
import { ingest, useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import { onWorkspaceEvent } from "../src/state/workspaceEvents";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";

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
const env = (seq: number, event: Event, sid = "p"): EventEnvelope => ({
  seq,
  ts: 10 * seq,
  session_id: sid,
  event,
});
const text = (seq: number, body: string) => env(seq, { type: "text_delta", text: body });
const stop: Array<() => void> = [];
afterEach(() => {
  for (const off of stop.splice(0)) off();
  clearCollabRefreshes();
  vi.useRealTimers();
  setBridge(original);
  bumpHubEpoch();
  useMesh.setState(initial, true);
});

it("原生微批即时提交一次，保留旧单件、回滚和跨 Hub 屏障；画面不触发 Store", () => {
  vi.useFakeTimers();
  const { bridge, emit } = createTestBridge();
  stop.push(startConnection(bridge));
  useMesh.setState({ hubId: "h", timelines: { p: { ...EMPTY_TIMELINE, loaded: true } } });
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
