// 通知批次收敛、跳转定位、桌面 Toast 分流、队列/父子提醒规则与瞬态事件异常隔离回归测试。

import { waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { HubConnectionState, HubEntry } from "../src/bridge/interface";
import type { Command, Event as MeshEvent, EventEnvelope, Session } from "../src/protocol";
import { createAlertBatcher } from "../src/state/alertBatch";
import { startConnection } from "../src/state/connection";
import {
  clearNotificationTarget,
  hasPendingNotification,
  isPermanentConnectError,
  receiveNotificationClick,
  resetNotificationTarget,
  resolveBootstrapNotification,
} from "../src/state/notificationTarget";
import { announceAlerts } from "../src/state/notify";
import {
  activeNotifyToastKeys,
  clearAllNotifyToasts,
  setNotifyToastNavigator,
} from "../src/state/notifyToast";
import { usePrefs } from "../src/state/prefs";
import { clearQueueHeld } from "../src/state/queueMeta";
import { currentHubEpoch } from "../src/state/rpc";
import { dismissToast, ingest, toast, useMesh } from "../src/state/store";
import { clearWatchedStreamSession } from "../src/state/streamWatch";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import type { Alert, QueuedMessage } from "../src/state/types";
import { emitWorkspaceEvent, onWorkspaceEvent } from "../src/state/workspaceEvents";
import { createTestBridge, defaultHubReply, testConnectedState, testHub } from "./fixtures/bridge";
import {
  resetMeshState,
  testApprovalEvent,
  testApprovalResolvedEvent,
  testEnvelope,
  testQuestionEvent,
  testQuestionResolvedEvent,
  testSession,
  testTurnFinished,
} from "./fixtures/domain";
import { createMultiHubHarness } from "./fixtures/harness";

const origHidden = Object.getOwnPropertyDescriptor(document, "hidden");
const origHasFocus = Object.getOwnPropertyDescriptor(document, "hasFocus");
const env = (seq: number, sid: string | null, event: MeshEvent) =>
  testEnvelope(seq, sid, event, 10_000 + seq);
const apEv = (seq: number, sid: string, id: string) => env(seq, sid, testApprovalEvent(id, sid));
const apRes = (seq: number, sid: string, id: string) =>
  env(seq, sid, testApprovalResolvedEvent(id));
const qEv = (seq: number, sid: string, id: string, deferred = false) =>
  env(seq, sid, testQuestionEvent(id, sid, { deferred }));
const qRes = (seq: number, sid: string, id: string) => env(seq, sid, testQuestionResolvedEvent(id));
const tStart = (seq: number, sid: string, id: string, kind: "chat" | "system" = "chat") =>
  env(seq, sid, { type: "turn_started", turn_id: id, kind });
const finEv = (seq: number, sid: string, id: string, ok = true, interrupted = false) =>
  env(seq, sid, testTurnFinished(id, ok, { interrupted }));

const tgt = (sessionId: string, kind: Alert["kind"], id: string, hubId = "hub-a") =>
  kind === "done" || kind === "failed"
    ? { hubId, sessionId, kind, turnId: id }
    : { hubId, sessionId, kind, requestId: id };

const al = (sessionId: string, kind: Alert["kind"], id: string, hubId = "hub-a"): Alert => ({
  title: sessionId,
  kind,
  error: kind === "failed" ? { code: "turn_failed", detail: "超时" } : null,
  away: true,
  target: tgt(sessionId, kind, id, hubId),
});

const run = (
  b: ReturnType<typeof createAlertBatcher>,
  evs: EventEnvelope[],
  alerts: Alert[],
  hub = "hub-a",
) => b.processBatch(hub, evs, alerts).map((x) => x.target);

function setDocFocusState(focused: boolean, hidden = false) {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
  Object.defineProperty(document, "hasFocus", { configurable: true, value: () => focused });
}

describe("alertBatch 纯状态机收敛、水位与回退", () => {
  it("同批已解决与同/跨批重复均不打扰；按 Hub/会话/请求 ID 隔离并保留正常轮次后的异步提问", () => {
    const b = createAlertBatcher();
    const ap2 = al("s2", "approval", "ap-2");
    const d1 = al("s1", "done", "t-1");
    const out = run(
      b,
      [
        apEv(1, "s1", "ap-1"),
        apRes(2, "s1", "ap-1"),
        qEv(3, "s1", "q-1"),
        qRes(4, "s1", "q-1"),
        apEv(5, "s2", "ap-2"),
        apEv(6, "s2", "ap-2"),
        env(7, "s2", { type: "request_escalated", request_id: "ap-2" }),
        finEv(8, "s1", "t-1"),
        finEv(9, "s1", "t-1"),
      ],
      [al("s1", "approval", "ap-1"), al("s1", "question", "q-1"), ap2, ap2, ap2, d1, d1],
    );
    expect(out).toEqual([tgt("s1", "done", "t-1"), tgt("s2", "approval", "ap-2")]);

    const esc = env(12, "s2", { type: "request_escalated", request_id: "ap-2" });
    const next = run(
      b,
      [apEv(10, "s1", "ap-open"), finEv(11, "s1", "t-1"), esc],
      [al("s1", "approval", "ap-open"), d1, ap2],
    );
    expect(next).toEqual([tgt("s1", "approval", "ap-open")]);

    const iso = createAlertBatcher();
    const ap1A = al("s1", "approval", "ap-1");
    expect(run(iso, [apEv(1, "s1", "ap-1"), apRes(2, "s1", "ap-1")], [ap1A])).toEqual([]);
    const hubBOut = run(
      iso,
      [apEv(1, "s1", "ap-1")],
      [al("s1", "approval", "ap-1", "hub-b")],
      "hub-b",
    );
    expect(hubBOut).toEqual([tgt("s1", "approval", "ap-1", "hub-b")]);
    const isoEvs = [
      apEv(3, "s2", "ap-1"),
      apEv(4, "s1", "ap-2"),
      qEv(5, "s3", "q-def", true),
      finEv(6, "s3", "t-def"),
    ];
    const isoAls = [
      al("s2", "approval", "ap-1"),
      al("s1", "approval", "ap-2"),
      al("s3", "question", "q-def"),
      al("s3", "done", "t-def"),
    ];
    expect(run(iso, isoEvs, isoAls)).toEqual([
      tgt("s3", "done", "t-def"),
      tgt("s2", "approval", "ap-1"),
      tgt("s1", "approval", "ap-2"),
      tgt("s3", "question", "q-def"),
    ]);
  });

  it("重连补齐静默旧完成、支持跨界实时、flushCatchup 保持水位防护、有界队列与 leaveHub/discardCatchup 回退", () => {
    const b = createAlertBatcher();
    b.onConnected("hub-a", 10, true);
    run(b, [finEv(11, "s1", "t-live0")], [al("s1", "done", "t-live0")]);

    b.onConnected("hub-a", 20, true);
    const p1Evs = [
      finEv(12, "s1", "t-old1"),
      finEv(13, "s2", "t-old2", false),
      apEv(14, "s1", "ap-later"),
      apEv(15, "child-1", "ap-child"),
    ];
    const p1Als = [
      al("s1", "done", "t-old1"),
      al("s2", "failed", "t-old2"),
      al("s1", "approval", "ap-later"),
      al("child-1", "approval", "ap-child"),
    ];
    expect(run(b, p1Evs, p1Als)).toEqual([]);
    const p2 = run(
      b,
      [apRes(18, "s1", "ap-later"), finEv(20, "s2", "t-old3"), finEv(21, "s1", "t-live1")],
      [al("s2", "done", "t-old3"), al("s1", "done", "t-live1")],
    );
    expect(p2).toEqual([tgt("s1", "done", "t-live1"), tgt("child-1", "approval", "ap-child")]);

    // flushCatchup 刷出未决审批但保持 catchupUntil 水位；DB 重置复位去重
    b.onConnected("hub-a", 100, true);
    const lagAl = al("s1", "approval", "ap-lag");
    expect(run(b, [apEv(25, "s1", "ap-lag")], [lagAl])).toEqual([]);
    expect(b.flushCatchup("hub-a").map((a) => a.target?.requestId)).toEqual(["ap-lag"]);
    expect(run(b, [finEv(50, "s1", "t-stale")], [al("s1", "done", "t-stale")])).toEqual([]);
    expect(run(b, [finEv(101, "s1", "t-live2")], [al("s1", "done", "t-live2")])).toHaveLength(1);
    b.onConnected("hub-a", 2, true);
    expect(run(b, [apEv(3, "s1", "ap-lag")], [lagAl])).toHaveLength(1);

    // 真实 ID 索引不卡无关审批 + 有界队列淘汰最旧且结算后不重发
    const realAls = [
      al("s-ghost", "approval", "ap-ghost"),
      al("s2", "approval", "ap-other", "hub-b"),
      al("s2", "approval", "ap-real"),
    ];
    expect(run(createAlertBatcher(), [apEv(1, "s2", "ap-real")], realAls)).toEqual([
      tgt("s2", "approval", "ap-real"),
    ]);

    const bounded = createAlertBatcher(2);
    bounded.onConnected("hub-a", 10, true);
    const bEvs = [apEv(1, "s1", "ap-1"), apEv(2, "s1", "ap-2"), apEv(3, "s1", "ap-3")];
    const bAls = [
      al("s1", "approval", "ap-1"),
      al("s1", "approval", "ap-2"),
      al("s1", "approval", "ap-3"),
    ];
    run(bounded, bEvs, bAls);
    expect(bounded.flushCatchup("hub-a").map((a) => a.target?.requestId)).toEqual(["ap-2", "ap-3"]);
    expect(bounded.flushCatchup("hub-a")).toEqual([]);
    const esc3 = env(11, "s1", { type: "request_escalated", request_id: "ap-3" });
    expect(run(bounded, [esc3], [al("s1", "approval", "ap-3")])).toEqual([]);

    // leaveHub 回退未收敛补齐的 handledTurns，防止重放复活僵尸审批
    const lb = createAlertBatcher();
    const apZ = al("s1", "approval", "ap-z", "h1");
    const zPair = [apEv(5, "s1", "ap-z"), finEv(6, "s1", "t1", true, true)];
    lb.onConnected("h1", 20, true);
    expect(run(lb, zPair, [apZ], "h1")).toEqual([]);
    lb.leaveHub("h1");
    lb.onConnected("h1", 20, true);
    expect(
      run(lb, [...zPair, env(20, "s1", { type: "text_delta", text: "done" })], [apZ], "h1"),
    ).toEqual([]);

    // discardCatchup 默认回退 lastSeenSeq，rollbackSeq=false 保水位
    const disc = createAlertBatcher();
    const ap1 = al("s1", "approval", "ap-1");
    disc.onConnected("hub-a", 10, true);
    disc.onConnected("hub-a", 30, true);
    run(disc, [apEv(20, "s1", "ap-1")], [ap1]);
    disc.discardCatchup("hub-a");
    expect(run(disc, [apEv(20, "s1", "ap-1")], [ap1])).toHaveLength(1);
    disc.onConnected("hub-a", 50, true);
    run(disc, [apEv(35, "s1", "ap-2")], []);
    disc.discardCatchup("hub-a", false);
    expect(run(disc, [apEv(35, "s1", "ap-2")], [al("s1", "approval", "ap-2")])).toEqual([]);
  });
});

describe("通知分流、notificationTarget、ingest 规则与连接恢复", () => {
  let stopConn: (() => void) | null = null;

  beforeEach(() => {
    clearAllNotifyToasts();
    clearQueueHeld();
    clearWatchedStreamSession();
    setNotifyToastNavigator(null);
    resetNotificationTarget();
    usePrefs.setState({ notify: { approval: true, done: true, failed: true, sound: false } });
    resetMeshState();
    setDocFocusState(true, false);
  });

  afterEach(() => {
    stopConn?.();
    stopConn = null;
    setNotifyToastNavigator(null);
    clearAllNotifyToasts();
    clearQueueHeld();
    clearWatchedStreamSession();
    resetNotificationTarget();
    if (origHidden) Object.defineProperty(document, "hidden", origHidden);
    else Reflect.deleteProperty(document, "hidden");
    if (origHasFocus) Object.defineProperty(document, "hasFocus", origHasFocus);
    else Reflect.deleteProperty(document, "hasFocus");
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("同批请求+解决不发通知但不丢 ingest 与未读；重连补齐静默旧完成且子审批可点击回跳", async () => {
    vi.useFakeTimers();
    setDocFocusState(false, false);
    const hub: HubEntry = testHub("hub-1", "主力机", { lanUrls: ["ws://127.0.0.1:9000"] });
    const main = testSession({ id: "s-main", title: "主会话", unread: true });
    const child = testSession({
      id: "s-child",
      title: "子协作",
      parent_id: "s-main",
      unread: false,
    });
    const notify = vi.fn().mockResolvedValue(undefined);
    const h = createMultiHubHarness({
      hubs: [hub],
      sessionsByHub: { "hub-1": [main, child] },
      defaultConnected: true,
      connectState: (id, entry): HubConnectionState =>
        testConnectedState(id, entry.name, { latestSeq: 10 }),
      settingsByHub: { "hub-1": { idle_minutes: 0 } },
      capabilities: { canNativeNotify: true },
      bridge: { connect: async () => undefined, disconnect: async () => undefined, notify },
    });
    const emitEnv = (envelope: EventEnvelope) =>
      h.emit({ kind: "envelope", hubId: "hub-1", envelope });
    const emitState = (connection: HubConnectionState) =>
      h.emit({ kind: "state_changed", hubId: "hub-1", connection });

    stopConn = startConnection(h.bridge);
    await vi.advanceTimersByTimeAsync(0);
    useMesh.setState({
      activeId: "other-view",
      mode: "chat",
      timelines: { "s-main": { ...EMPTY_TIMELINE, loaded: true } },
    });
    ingest([tStart(10, "s-main", "t-init")]);

    emitEnv(apEv(11, "s-main", "ap-same"));
    emitEnv(apRes(12, "s-main", "ap-same"));
    await vi.advanceTimersByTimeAsync(20);
    expect(notify).not.toHaveBeenCalled();
    expect(useMesh.getState().lastSeq).toBe(12);
    const turn = useMesh.getState().timelines["s-main"]?.entries[0];
    expect(turn?.kind === "turn" ? turn.parts : []).toMatchObject([
      { kind: "approval", id: "ap-same", decision: "allow" },
    ]);
    expect(useMesh.getState().sessions.find((s) => s.id === "s-main")?.unread).toBe(true);
    expect(h.invoked.some((x) => x.command.type === "mark_session_read")).toBe(false);

    emitState({ state: "reconnecting", attempt: 1 });
    emitState(testConnectedState("hub-1", "主力机", { latestSeq: 20 }));
    emitEnv(finEv(15, "s-main", "t-old"));
    emitEnv(apEv(18, "s-child", "ap-child"));
    emitEnv(finEv(20, "s-main", "t-old2", false));
    await vi.advanceTimersByTimeAsync(20);

    const expectedTarget = tgt("s-child", "approval", "ap-child", "hub-1");
    expect(notify).toHaveBeenCalledTimes(1);
    expect(notify).toHaveBeenCalledWith("子协作", "等待审批", expectedTarget);
    h.emit({ kind: "notification_clicked", target: notify.mock.calls[0]?.[2] });
    expect(useMesh.getState().activeId).toBe("s-child");
    expect(useMesh.getState().notificationTarget).toMatchObject(expectedTarget);
  });

  it("notificationTarget 瞬态断连可重试且跨重连保留、设置页带回并区分永久错误", async () => {
    const perm = [
      isPermanentConnectError("unauthorized"),
      isPermanentConnectError("transport"),
      isPermanentConnectError("timeout"),
    ];
    expect(perm).toEqual([true, false, false]);

    const hub = testHub("hub-a", "Hub A");
    const s1 = testSession({ id: "s1", title: "目标会话" });
    const transportDown: HubConnectionState = {
      state: "disconnected",
      reason: { code: "transport", detail: "lost" },
    };
    useMesh.setState({
      hubId: "hub-a",
      hubs: [hub],
      sessions: [s1],
      mode: "chat",
      connection: transportDown,
    });
    const connectFn = vi.fn(async () => undefined);
    resolveBootstrapNotification(null, connectFn, () => 1);
    const target = { hubId: "hub-a", sessionId: "s1", kind: "done" as const, turnId: "t1" };
    expect(receiveNotificationClick(target, connectFn, () => 1)).toBe(true);
    expect(hasPendingNotification("hub-a")).toBe(true);
    expect(receiveNotificationClick(target, connectFn, () => 1)).toBe(true);
    expect(connectFn).toHaveBeenCalledTimes(2);
    clearNotificationTarget();

    useMesh.setState({ mode: "settings", notificationTarget: { id: 9, ...target } });
    expect(receiveNotificationClick(target, connectFn, () => 1)).toBe(true);
    expect(useMesh.getState().mode).toBe("chat");

    resetNotificationTarget();
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [hub],
      getHubState: async () => testConnectedState("hub-a", "Hub A", { latestSeq: 10 }),
      invoke: async (_h, cmd) => defaultHubReply(cmd, { name: "Hub A", sessions: [s1] }),
    });
    stopConn = startConnection(bridge);
    await Promise.resolve();
    await Promise.resolve();
    resolveBootstrapNotification(null, async () => undefined, currentHubEpoch);
    useMesh.setState({ hubs: [hub], hubId: "hub-a", sessions: [] });
    receiveNotificationClick(target, async () => undefined, currentHubEpoch);
    emit({ kind: "state_changed", hubId: "hub-a", connection: transportDown });
    useMesh.setState({ sessions: [s1] });
    const up = testConnectedState("hub-a", "Hub A", { latestSeq: 12 });
    emit({ kind: "state_changed", hubId: "hub-a", connection: up });
    await vi.waitFor(() => expect(useMesh.getState().activeId).toBe("s1"));
  });

  it("桌面聚焦跳转 Toast 导航/8s 自动撤回/偏好门控/away=false 静默，以及 toast 定时器清理与引用稳定", () => {
    vi.useFakeTimers();
    const notify = vi.fn().mockResolvedValue(undefined);
    const { bridge } = createTestBridge({
      capabilities: { canNativeNotify: true, nativeBackgroundNotify: false },
      notify,
    });
    const jumped: unknown[] = [];
    setNotifyToastNavigator((target) => {
      jumped.push(target);
    });

    announceAlerts(bridge, [al("s-b", "done", "t-done", "hub-1")]);
    expect(notify).not.toHaveBeenCalled();
    expect(useMesh.getState().toasts[0]?.text).toBe("s-b · 已完成");
    expect(activeNotifyToastKeys()).toHaveLength(1);
    useMesh.getState().toasts[0]?.action?.onClick();
    expect(jumped).toEqual([{ hubId: "hub-1", sessionId: "s-b", kind: "done", turnId: "t-done" }]);
    expect(useMesh.getState().toasts).toHaveLength(0);

    announceAlerts(bridge, [al("s-b", "failed", "t-fail", "hub-1")]);
    expect(useMesh.getState().toasts[0]?.tone).toBe("error");
    vi.advanceTimersByTime(8_000);
    expect(useMesh.getState().toasts).toHaveLength(0);
    expect(activeNotifyToastKeys()).toHaveLength(0);

    announceAlerts(bridge, [
      { ...al("s-a", "done", "t-self", "hub-1"), away: false },
      { ...al("s-a", "failed", "t-self-fail", "hub-1"), away: false },
    ]);
    expect(useMesh.getState().toasts).toHaveLength(0);

    usePrefs.getState().setNotify({ done: false, failed: true });
    announceAlerts(bridge, [
      al("s-b", "done", "t-off", "hub-1"),
      al("s-b", "failed", "t-on", "hub-1"),
    ]);
    expect(useMesh.getState().toasts).toHaveLength(1);
    expect(useMesh.getState().toasts[0]?.tone).toBe("error");

    clearAllNotifyToasts();
    const clearSpy = vi.spyOn(window, "clearTimeout");
    dismissToast(toast("one"));
    expect(clearSpy).toHaveBeenCalled();
    clearSpy.mockClear();
    for (const m of ["a", "b", "c", "d"]) toast(m);
    expect(clearSpy).toHaveBeenCalled();
    const before = useMesh.getState().toasts;
    dismissToast(999_999);
    expect(useMesh.getState().toasts).toBe(before);
  });

  it("搁置队列放行系统完成、独立运行旧子会话不静音父直聊、重启校验运行中子会话，且工作区事件异常隔离", async () => {
    const pairs = (evs: EventEnvelope[]) => ingest(evs).map((a) => [a.kind, a.target?.turnId]);
    const qUpd = (seq: number, queue: QueuedMessage[], held: boolean) =>
      env(seq, "s1", { type: "queue_updated", queue, held });
    const s1 = testSession({ id: "s1", title: "定时巡检" });
    const q1: QueuedMessage = { id: "q-1", text: "搁置消息", images: [], queued_at: 100 };
    useMesh.setState({ hubId: "hub-1", sessions: [s1], activeId: "other", mode: "chat" });

    expect(
      pairs([qUpd(1, [q1], true), tStart(2, "s1", "t-sys-1", "system"), finEv(3, "s1", "t-sys-1")]),
    ).toEqual([["done", "t-sys-1"]]);
    expect(pairs([tStart(4, "s1", "t-sys-2", "system"), finEv(5, "s1", "t-sys-2")])).toEqual([
      ["done", "t-sys-2"],
    ]);
    const activeQ = [
      qUpd(6, [q1], false),
      tStart(7, "s1", "t-active-1"),
      finEv(8, "s1", "t-active-1"),
      finEv(9, "s1", "t-active-fail", false),
    ];
    expect(pairs(activeQ)).toEqual([["failed", "t-active-fail"]]);
    expect(pairs([qUpd(10, [], false), finEv(11, "s1", "t-final")])).toEqual([["done", "t-final"]]);

    // 独立运行的旧子会话不永久静音父会话后续直聊，仅本轮新派发协作等待回合抑制早报
    const parent = testSession({ id: "p-flux", title: "父会话" });
    const oldChild = testSession({ id: "c-old", parent_id: "p-flux", status: "running" });
    const freshChild = testSession({ id: "c-new", parent_id: "p-flux", status: "idle" });
    const upd = (seq: number, s: Session, patch: Partial<Session>) =>
      env(seq, s.id, {
        type: "session_updated",
        session: { ...s, ...patch, updated_at: s.updated_at + seq },
      });
    useMesh.setState({ sessions: [parent, oldChild, freshChild], activeId: "other", mode: "chat" });

    const direct1 = [
      env(12, "p-flux", { type: "user_message", text: "查日志", images: [] }),
      tStart(13, "p-flux", "t-chat-1"),
      finEv(14, "p-flux", "t-chat-1"),
    ];
    expect(pairs(direct1)).toEqual([["done", "t-chat-1"]]);
    const direct2 = [
      tStart(15, "p-flux", "t-chat-2"),
      upd(16, oldChild, { status: "waiting_approval" }),
      finEv(17, "p-flux", "t-chat-2"),
    ];
    expect(pairs(direct2)).toEqual([["done", "t-chat-2"]]);
    const collabTurn = {
      turn_id: "ct-1",
      parent_id: "p-flux",
      child_id: "c-new",
      round: 1,
      status: "running" as const,
      start_seq: 1,
      end_seq: null,
      summary: null,
      error: null,
      handled_at: null,
      created_at: freshChild.updated_at + 100,
      finished_at: null,
    };
    const delEvs = [
      tStart(18, "p-flux", "t-delegate"),
      upd(19, freshChild, { status: "running" }),
      env(20, "p-flux", { type: "collab_turn_updated", turn: collabTurn }),
      finEv(21, "p-flux", "t-delegate"),
    ];
    expect(ingest(delEvs)).toEqual([]);
    expect(pairs([tStart(22, "p-flux", "t-chat-3"), finEv(23, "p-flux", "t-chat-3")])).toEqual([
      ["done", "t-chat-3"],
    ]);
    const sysEvs = [
      upd(24, freshChild, { status: "idle" }),
      tStart(25, "p-flux", "t-sys-done", "system"),
      finEv(26, "p-flux", "t-sys-done"),
    ];
    expect(pairs(sysEvs)).toEqual([["done", "t-sys-done"]]);
    expect(ingest([finEv(27, "c-new", "t-child-own")])).toEqual([]);

    // emitWorkspaceEvent 隔离单监听器异常，runIngest 混合批不丢后续常规事件与提醒
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const received: number[] = [];
    const offBad = onWorkspaceEvent(() => {
      throw new Error("listener boom");
    });
    const offGood = onWorkspaceEvent((e) => received.push(e.seq));
    try {
      expect(() => emitWorkspaceEvent(env(1, "s1", { type: "bg_tasks_changed" }))).not.toThrow();
      useMesh.setState({ sessions: [s1], activeId: "other" });
      const mixed = ingest([
        env(28, "s1", { type: "bg_tasks_changed" }),
        upd(29, s1, { title: "更新标题" }),
        finEv(30, "s1", "t-after-ephemeral"),
      ]);
      expect(received).toEqual([1, 28]);
      expect(errSpy).toHaveBeenCalledTimes(2);
      expect(useMesh.getState().lastSeq).toBe(30);
      expect(mixed.map((a) => [a.kind, a.title, a.target?.turnId])).toEqual([
        ["done", "更新标题", "t-after-ephemeral"],
      ]);
    } finally {
      offBad();
      offGood();
    }

    // Hub 重启同库恢复时存在 running 子会话不跳过 list_sessions，避免滞留子会话静音父提醒
    const p1 = testSession({ id: "p1", title: "主会话", status: "idle", updated_at: 100 });
    const cRun = testSession({ id: "c1", parent_id: "p1", status: "running", updated_at: 100 });
    let serverSessions: Session[] = [p1, cRun];
    let listCalls = 0;
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [testHub("hub-a", "Hub A")],
      getHubState: async () => testConnectedState("hub-a", "Hub A", { latestSeq: 10 }),
      invoke: async (_h, cmd: Command) =>
        cmd.type === "list_sessions"
          ? ((listCalls += 1), { type: "sessions", sessions: serverSessions })
          : defaultHubReply(cmd, { name: "Hub A", sessions: serverSessions }),
    });
    stopConn = startConnection(bridge);
    await waitFor(() => expect(listCalls).toBe(1));
    serverSessions = [p1, { ...cRun, status: "idle", updated_at: 200 }];
    emit({
      kind: "state_changed",
      hubId: "hub-a",
      connection: { state: "reconnecting", attempt: 1 },
    });
    const reconn = testConnectedState("hub-a", "Hub A", { latestSeq: 12 });
    emit({ kind: "state_changed", hubId: "hub-a", connection: reconn });
    await waitFor(() => expect(listCalls).toBe(2));
    await waitFor(() =>
      expect(useMesh.getState().sessions.find((s) => s.id === "c1")?.status).toBe("idle"),
    );
    expect(ingest([finEv(13, "p1", "t-after-restart")]).map((a) => a.kind)).toEqual(["done"]);
  });
});
