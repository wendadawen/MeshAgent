// Fix-W1-07a 回归测试：桌面聚焦完成/失败跳转 Toast、搁置队列放行、父会话防永久静音、WKWebView 失焦同步与瞬态事件异常隔离。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Command, Event, Reply } from "../src/protocol";
import { bindHubFocusSync } from "../src/state/focusSync";
import { announceAlerts } from "../src/state/notify";
import {
  activeNotifyToastKeys,
  clearAllNotifyToasts,
  setNotifyToastNavigator,
} from "../src/state/notifyToast";
import { usePrefs } from "../src/state/prefs";
import { clearQueueHeld } from "../src/state/queueMeta";
import { ingest, useMesh } from "../src/state/store";
import { clearWatchedStreamSession } from "../src/state/streamWatch";
import type { QueuedMessage } from "../src/state/types";
import { emitWorkspaceEvent, onWorkspaceEvent } from "../src/state/workspaceEvents";
import { createTestBridge, testConnectedState } from "./fixtures/bridge";
import {
  flushMicrotasks,
  resetMeshState,
  testEnvelope,
  testSession,
  testTurnFinished,
} from "./fixtures/domain";

const origHidden = Object.getOwnPropertyDescriptor(document, "hidden");
const origHasFocus = Object.getOwnPropertyDescriptor(document, "hasFocus");

const env = (seq: number, sid: string | null, event: Event) =>
  testEnvelope(seq, sid, event, 10_000 + seq);

function setDocFocusState(focused: boolean, hidden = false) {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
  Object.defineProperty(document, "hasFocus", {
    configurable: true,
    value: () => focused,
  });
}

describe("Fix-W1-07a: 通知分流、失焦同步与事件异常隔离回归", () => {
  beforeEach(() => {
    clearAllNotifyToasts();
    clearQueueHeld();
    clearWatchedStreamSession();
    setNotifyToastNavigator(null);
    usePrefs.setState({
      notify: { approval: true, done: true, failed: true, sound: false },
    });
    resetMeshState();
    setDocFocusState(true, false);
  });

  afterEach(() => {
    setNotifyToastNavigator(null);
    clearAllNotifyToasts();
    clearQueueHeld();
    clearWatchedStreamSession();
    if (origHidden) Object.defineProperty(document, "hidden", origHidden);
    else Reflect.deleteProperty(document, "hidden");
    if (origHasFocus) Object.defineProperty(document, "hasFocus", origHasFocus);
    else Reflect.deleteProperty(document, "hasFocus");
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("BUG-755: 桌面聚焦于会话 A 时放行其他会话 B 的 done/failed 应用内跳转 Toast，尊重偏好与当前会话不打扰", () => {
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

    // 1. 聚焦在会话 A 时，会话 B 完成（away=true）应弹应用内可点击跳转 Toast，不弹系统原生通知。
    announceAlerts(bridge, [
      {
        title: "会话 B",
        kind: "done",
        error: null,
        away: true,
        target: { hubId: "hub-1", sessionId: "s-b", kind: "done", turnId: "t-done" },
      },
    ]);
    expect(notify).not.toHaveBeenCalled();
    expect(useMesh.getState().toasts).toHaveLength(1);
    expect(useMesh.getState().toasts[0]?.text).toBe("会话 B · 已完成");
    expect(useMesh.getState().toasts[0]?.action?.label).toBe("前往查看");
    expect(activeNotifyToastKeys()).toHaveLength(1);

    // 点击「前往查看」触发导航并撤回 Toast。
    useMesh.getState().toasts[0]?.action?.onClick();
    expect(jumped).toEqual([{ hubId: "hub-1", sessionId: "s-b", kind: "done", turnId: "t-done" }]);
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 2. 会话 B 失败（away=true）弹出 error 语义跳转 Toast，8 秒后自动撤回。
    announceAlerts(bridge, [
      {
        title: "会话 B",
        kind: "failed",
        error: { code: "turn_failed", detail: "超时" },
        away: true,
        target: { hubId: "hub-1", sessionId: "s-b", kind: "failed", turnId: "t-fail" },
      },
    ]);
    expect(useMesh.getState().toasts).toHaveLength(1);
    expect(useMesh.getState().toasts[0]?.tone).toBe("error");
    vi.advanceTimersByTime(8_000);
    expect(useMesh.getState().toasts).toHaveLength(0);
    expect(activeNotifyToastKeys()).toHaveLength(0);

    // 3. 当前正在直视会话 A 本身（away=false）时绝不弹 Toast 也不弹系统通知。
    announceAlerts(bridge, [
      {
        title: "会话 A",
        kind: "done",
        error: null,
        away: false,
        target: { hubId: "hub-1", sessionId: "s-a", kind: "done", turnId: "t-self" },
      },
      {
        title: "会话 A",
        kind: "failed",
        error: null,
        away: false,
        target: { hubId: "hub-1", sessionId: "s-a", kind: "failed", turnId: "t-self-fail" },
      },
    ]);
    expect(useMesh.getState().toasts).toHaveLength(0);
    expect(notify).not.toHaveBeenCalled();

    // 4. 尊重用户关闭完成/失败通知偏好。
    usePrefs.getState().setNotify({ done: false, failed: true });
    announceAlerts(bridge, [
      {
        title: "会话 B",
        kind: "done",
        error: null,
        away: true,
        target: { hubId: "hub-1", sessionId: "s-b", kind: "done", turnId: "t-pref-off" },
      },
      {
        title: "会话 B",
        kind: "failed",
        error: null,
        away: true,
        target: { hubId: "hub-1", sessionId: "s-b", kind: "failed", turnId: "t-pref-on" },
      },
    ]);
    expect(useMesh.getState().toasts).toHaveLength(1);
    expect(useMesh.getState().toasts[0]?.tone).toBe("error");

    // 5. 窗口失焦时改为系统原生通知，不再弹应用内 Toast。
    clearAllNotifyToasts();
    usePrefs.getState().setNotify({ done: true, failed: true });
    setDocFocusState(false, false);
    announceAlerts(bridge, [
      {
        title: "会话 B",
        kind: "done",
        error: null,
        away: true,
        target: { hubId: "hub-1", sessionId: "s-b", kind: "done", turnId: "t-bg" },
      },
    ]);
    expect(notify).toHaveBeenCalledTimes(1);
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("BUG-756: 排队处于搁置态（held=true）时不吞后台任务/定时器系统回合完成通知，仅非空且未搁置队列才抑制", () => {
    const s1 = testSession({ id: "s1", title: "定时巡检" });
    const q1: QueuedMessage = { id: "q-1", text: "搁置中的消息", images: [], queued_at: 100 };
    useMesh.setState({ hubId: "hub-1", sessions: [s1], activeId: "other", mode: "chat" });

    // 1. 同批进入 held=true 后系统唤醒回合完成 -> 不抑制，正常发出 done 通知。
    const sameBatch = ingest([
      env(1, "s1", { type: "queue_updated", queue: [q1], held: true }),
      env(2, "s1", { type: "turn_started", turn_id: "t-sys-1", kind: "system" }),
      env(3, "s1", testTurnFinished("t-sys-1", true)),
    ]);
    expect(sameBatch.map((a) => [a.kind, a.target?.turnId])).toEqual([["done", "t-sys-1"]]);

    // 2. 跨批在队列仍为 held=true 期间再次完成系统回合 -> 仍正常发出 done 通知。
    const crossBatch = ingest([
      env(4, "s1", { type: "turn_started", turn_id: "t-sys-2", kind: "system" }),
      env(5, "s1", testTurnFinished("t-sys-2", true)),
    ]);
    expect(crossBatch.map((a) => [a.kind, a.target?.turnId])).toEqual([["done", "t-sys-2"]]);

    // 3. 队列解除搁置（held=false 且非空）后完成回合 -> 将自动出队，正常抑制 done，失败仍放行。
    const activeQueue = ingest([
      env(6, "s1", { type: "queue_updated", queue: [q1], held: false }),
      env(7, "s1", { type: "turn_started", turn_id: "t-active-1", kind: "chat" }),
      env(8, "s1", testTurnFinished("t-active-1", true)),
      env(9, "s1", testTurnFinished("t-active-fail", false)),
    ]);
    expect(activeQueue.map((a) => [a.kind, a.target?.turnId])).toEqual([
      ["failed", "t-active-fail"],
    ]);

    // 4. 队列清空后完成回合 -> 恢复发出 done。
    const drained = ingest([
      env(10, "s1", { type: "queue_updated", queue: [], held: false }),
      env(11, "s1", testTurnFinished("t-final", true)),
    ]);
    expect(drained.map((a) => [a.kind, a.target?.turnId])).toEqual([["done", "t-final"]]);
  });

  it("BUG-759: 独立运行的旧子会话不再永久静音父会话后续直聊回合，仅抑制本轮新派发且仍忙碌的协作等待回合", () => {
    const parent = testSession({ id: "p-flux", title: "FluxLLM开发" });
    const oldChild = testSession({
      id: "c-old",
      parent_id: "p-flux",
      title: "长跑子任务",
      status: "running",
    });
    const freshChild = testSession({
      id: "c-new",
      parent_id: "p-flux",
      title: "本轮子任务",
      status: "idle",
    });
    useMesh.setState({
      hubId: "hub-1",
      sessions: [parent, oldChild, freshChild],
      activeId: "other",
      mode: "chat",
    });

    // 1. 已有独立运行的旧子会话 c-old 在后台忙碌时，用户直接向父会话提问并完成 -> 必须发出 done。
    const directChat = ingest([
      env(1, "p-flux", { type: "user_message", text: "查一下日志", images: [] }),
      env(2, "p-flux", { type: "turn_started", turn_id: "t-chat-1", kind: "chat" }),
      env(3, "p-flux", testTurnFinished("t-chat-1", true)),
    ]);
    expect(directChat.map((a) => [a.kind, a.target?.turnId])).toEqual([["done", "t-chat-1"]]);

    // 2. 即使旧子会话在直聊期间从 running 切到 waiting_approval，也绝不静音父会话本轮直聊完成。
    const whileOldWaits = ingest([
      env(4, "p-flux", { type: "turn_started", turn_id: "t-chat-2", kind: "chat" }),
      env(5, "c-old", {
        type: "session_updated",
        session: { ...oldChild, status: "waiting_approval", updated_at: oldChild.updated_at + 100 },
      }),
      env(6, "p-flux", testTurnFinished("t-chat-2", true)),
    ]);
    expect(whileOldWaits.map((a) => [a.kind, a.target?.turnId])).toEqual([["done", "t-chat-2"]]);

    // 3. 本轮父会话明确派发新协作子会话 c-new 且 c-new 仍在执行 -> 本轮抑制早报，但下一轮直聊立即恢复提醒。
    const delegatedTurn = ingest([
      env(7, "p-flux", { type: "turn_started", turn_id: "t-delegate", kind: "chat" }),
      env(8, "c-new", {
        type: "session_updated",
        session: { ...freshChild, status: "running", updated_at: freshChild.updated_at + 100 },
      }),
      env(9, "p-flux", {
        type: "collab_turn_updated",
        turn: {
          turn_id: "ct-1",
          parent_id: "p-flux",
          child_id: "c-new",
          round: 1,
          status: "running",
          start_seq: 1,
          end_seq: null,
          summary: null,
          error: null,
          handled_at: null,
          created_at: freshChild.updated_at + 100,
          finished_at: null,
        },
      }),
      env(10, "p-flux", testTurnFinished("t-delegate", true)),
    ]);
    expect(delegatedTurn).toEqual([]);

    // 紧接着用户在 c-new 仍运行期间继续向父会话发直聊 -> 不再被永久静音，正常发出 done。
    const followUpDirect = ingest([
      env(11, "p-flux", { type: "turn_started", turn_id: "t-chat-3", kind: "chat" }),
      env(12, "p-flux", testTurnFinished("t-chat-3", true)),
    ]);
    expect(followUpDirect.map((a) => [a.kind, a.target?.turnId])).toEqual([["done", "t-chat-3"]]);

    // 4. c-new 在父会话系统唤醒回合前已结束，即使 c-old 仍在忙碌，父会话总结回合完成也正常发出 done。
    const systemSummary = ingest([
      env(13, "c-new", {
        type: "session_updated",
        session: { ...freshChild, status: "idle", updated_at: freshChild.updated_at + 200 },
      }),
      env(14, "p-flux", { type: "turn_started", turn_id: "t-sys-done", kind: "system" }),
      env(15, "p-flux", testTurnFinished("t-sys-done", true)),
    ]);
    expect(systemSummary.map((a) => [a.kind, a.target?.turnId])).toEqual([["done", "t-sys-done"]]);

    // 5. 子会话自身的 turn_finished 仍保持静默。
    expect(ingest([env(16, "c-new", testTurnFinished("t-child-own", true))])).toEqual([]);
  });

  it("BUG-757: WKWebView blur 时即使 document.hasFocus() 仍为 true，也强制推送 SetFocus(active=false) 且失焦态不漂移", async () => {
    vi.useFakeTimers();
    const sent: Array<Extract<Command, { type: "set_focus" }>> = [];
    let failNext = false;
    const { bridge } = createTestBridge({
      capabilities: { nativeBackgroundNotify: false },
      invoke: async (_hubId, cmd: Command): Promise<Reply> => {
        if (cmd.type === "set_focus") {
          sent.push(cmd);
          if (failNext) {
            failNext = false;
            throw new Error("transient blur fail");
          }
        }
        return { type: "ok" };
      },
    });
    const s1 = testSession({ id: "s1", title: "当前会话" });
    useMesh.setState({
      hubId: "hub-a",
      activeId: "s1",
      mode: "chat",
      narrowView: "chat",
      sessions: [s1],
      connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 1 },
    });

    // 初始窗口聚焦：上报 active=true。
    setDocFocusState(true, false);
    const unbind = bindHubFocusSync(bridge);
    try {
      expect(sent.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: "s1",
        active: true,
        desktop: true,
      });

      // 1. 模拟 WKWebView 切窗瞬间：触发 blur 时 document.hasFocus() 尚未翻为 false。
      // 首次推送模拟瞬态失败，验证立即上报 active=false 且退避重试仍保持 active=false。
      failNext = true;
      window.dispatchEvent(new Event("blur"));
      expect(sent.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: null,
        active: false,
        desktop: true,
      });
      await flushMicrotasks();
      await vi.advanceTimersByTimeAsync(500);
      await flushMicrotasks();
      expect(sent.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: null,
        active: false,
        desktop: true,
      });

      // 失焦期间发生切链（connGen 递增）但 document.hasFocus() 仍为 true，不得漂移回 active=true。
      useMesh.setState({
        connection: { ...testConnectedState("hub-a", "Hub A"), connGen: 2 },
      });
      expect(sent.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: null,
        active: false,
        desktop: true,
      });

      // 2. 窗口重新聚焦：恢复 active=true 与 session_id="s1"。
      window.dispatchEvent(new Event("focus"));
      expect(sent.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: "s1",
        active: true,
        desktop: true,
      });

      // 3. visibilitychange(hidden=true) 即使 hasFocus() 仍为 true 也强制推送 active=false。
      setDocFocusState(true, true);
      document.dispatchEvent(new Event("visibilitychange"));
      expect(sent.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: null,
        active: false,
        desktop: true,
      });

      // 恢复可见后回到 active=true。
      setDocFocusState(true, false);
      document.dispatchEvent(new Event("visibilitychange"));
      expect(sent.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: "s1",
        active: true,
        desktop: true,
      });

      // 4. pagehide 强制推送 active=false。
      window.dispatchEvent(new Event("pagehide"));
      expect(sent.at(-1)).toMatchObject({
        type: "set_focus",
        session_id: null,
        active: false,
        desktop: true,
      });
    } finally {
      unbind();
    }
  });

  it("BUG-981: emitWorkspaceEvent 隔离单监听器异常，不阻断后续监听器也不丢弃同批常规事件", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const received: number[] = [];
    const offBad = onWorkspaceEvent(() => {
      throw new Error("listener boom");
    });
    const offGood = onWorkspaceEvent((e) => {
      received.push(e.seq);
    });
    try {
      // 1. 直接派发瞬态事件：单监听器抛错不影响后续监听器。
      expect(() => emitWorkspaceEvent(env(1, "s1", { type: "bg_tasks_changed" }))).not.toThrow();
      expect(received).toEqual([1]);
      expect(errSpy).toHaveBeenCalledTimes(1);

      // 2. runIngest 混合批处理：瞬态事件监听器抛错后，同批常规事件仍完整入库并产出完成提醒。
      const s1 = testSession({ id: "s1", title: "混合批次会话" });
      useMesh.setState({ hubId: "hub-1", sessions: [s1], activeId: "other", mode: "chat" });
      const alerts = ingest([
        env(2, "s1", { type: "bg_tasks_changed" }),
        env(3, "s1", {
          type: "session_updated",
          session: { ...s1, title: "更新后的标题", updated_at: s1.updated_at + 100 },
        }),
        env(4, "s1", testTurnFinished("t-after-ephemeral", true)),
      ]);
      expect(received).toEqual([1, 2]);
      expect(useMesh.getState().lastSeq).toBe(4);
      expect(useMesh.getState().sessions.find((x) => x.id === "s1")?.title).toBe("更新后的标题");
      expect(alerts.map((a) => [a.kind, a.title, a.target?.turnId])).toEqual([
        ["done", "更新后的标题", "t-after-ephemeral"],
      ]);
    } finally {
      offBad();
      offGood();
    }
  });
});
