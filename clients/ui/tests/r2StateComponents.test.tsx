// 第 2 轮修复 Batch 2C-1 回归单测：离线缓存 P0、状态层 P1/P2、Bridge 契约与纯展示组件无障碍/浮层。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { BRIDGE_EVENT_CHANNEL, type HubEntry } from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import { QuestionCard } from "../src/components/DecisionCards";
import { Dialog, Lightbox } from "../src/components/overlays";
import { QuestionStepper, type QuestionDraftState } from "../src/components/QuestionStepper";
import { SearchableSelect } from "../src/components/SearchableSelect";
import type { EventEnvelope, Reply, Session } from "../src/protocol";
import { answer, decide, ensureLoaded } from "../src/state/actions";
import { startConnection } from "../src/state/connection";
import {
  clearPersistedDraftsForHub,
  flushPersistedDrafts,
  loadPersistedHubDraft,
  persistHubDraft,
} from "../src/state/drafts";
import { idleCountdownText } from "../src/state/format";
import { loadPending } from "../src/state/hubActions";
import { hydrateHubOffline } from "../src/state/hubSync";
import { bindActiveSessionSync } from "../src/state/notify";
import {
  activeNotifyToastKeys,
  clearAllNotifyToasts,
  setNotifyToastNavigator,
  showNotifyToast,
} from "../src/state/notifyToast";
import {
  CACHE_SCHEMA_VERSION,
  cancelAllCacheWrites,
  clearAllOfflineCache,
  createIndexedDbBackend,
  createMemoryOfflineCacheBackend,
  readShellCache,
  readTimelineCache,
  scheduleShellCacheWrite,
  setOfflineCacheBackend,
  writeShellCacheNow,
  writeTimelineCacheNow,
} from "../src/state/offlineCache";
import { currentHubEpoch, setBridge } from "../src/state/rpc";
import {
  createEmptyHubState,
  loadingBuffers,
  restoreSessionList,
  toast,
  useMesh,
} from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { applyTimelineBatch, forgetTimelines } from "../src/state/timelineCache";
import { createTestBridge, testConnectedState, testHub, testHubSettings } from "./fixtures/bridge";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function sess(id: string, title = id, overrides: Partial<Session> = {}): Session {
  return makeSession({ id, title, provider: "claude", model: "sonnet", ...overrides });
}

function env(seq: number, sessionId: string | null, event: EventEnvelope["event"]): EventEnvelope {
  return { seq, ts: 1000 + seq, session_id: sessionId, event };
}

const origHidden = Object.getOwnPropertyDescriptor(document, "hidden");
function setDocHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
}

beforeEach(() => {
  window.localStorage.clear();
  clearAllNotifyToasts();
  setNotifyToastNavigator(null);
  forgetTimelines();
  loadingBuffers.clear();
  setDocHidden(false);
  useMesh.setState({
    ...createEmptyHubState(),
    hubs: [],
    hubId: null,
    connection: { state: "disconnected", reason: null },
    toasts: [],
    drafts: {},
    hubDrafts: {},
  });
});

afterEach(() => {
  cleanup();
  cancelAllCacheWrites();
  setOfflineCacheBackend(null);
  setNotifyToastNavigator(null);
  clearAllNotifyToasts();
  loadingBuffers.clear();
  if (origHidden) Object.defineProperty(document, "hidden", origHidden);
  else Reflect.deleteProperty(document, "hidden");
  vi.restoreAllMocks();
});

describe("一、离线缓存 P0 根治", () => {
  it("单个快照损坏仅删对应 Hub 或单条时间线，绝不清空其他 Hub 缓存", async () => {
    const mem = createMemoryOfflineCacheBackend();
    setOfflineCacheBackend(mem);

    const tlOk = {
      ...foldEvents(
        [env(1, "s-ok", { type: "user_message", text: "正常记录", images: [] })],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    await writeShellCacheNow("hub-a", [sess("sa", "A")], "sa");
    await writeShellCacheNow("hub-b", [sess("sb", "B")], "sb");
    await writeTimelineCacheNow("hub-b", "s-ok", tlOk);

    // 破坏 hub-a 的 shell 快照：仅删除 hub-a，hub-b 完整保留
    mem.shells.set("hub-a", { schemaVersion: CACHE_SCHEMA_VERSION, hubId: "wrong-hub" });
    expect(await readShellCache("hub-a")).toBeNull();
    expect(mem.shells.has("hub-a")).toBe(false);
    expect((await readShellCache("hub-b"))?.hubId).toBe("hub-b");
    expect((await readTimelineCache("hub-b", "s-ok"))?.sessionId).toBe("s-ok");

    // 破坏 hub-b 的单条时间线：仅删除该条记录，hub-b 的 shell 与另一条正常时间线完整保留
    mem.timelines.set("hub-b\0s-bad", {
      schemaVersion: CACHE_SCHEMA_VERSION,
      hubId: "hub-b",
      sessionId: "mismatch",
      timeline: tlOk,
      updatedAt: 1,
    });
    expect(await readTimelineCache("hub-b", "s-bad")).toBeNull();
    expect(mem.timelines.has("hub-b\0s-bad")).toBe(false);
    expect((await readShellCache("hub-b"))?.hubId).toBe("hub-b");
    expect((await readTimelineCache("hub-b", "s-ok"))?.sessionId).toBe("s-ok");
  });

  it("clearAllOfflineCache 先递增代际、取消防抖写并等待在途写收敛，防止残余数据回写", async () => {
    const gate = deferred<void>();
    const mem = createMemoryOfflineCacheBackend();
    const origWriteShell = mem.writeShell;
    mem.writeShell = async (snap) => {
      await gate.promise;
      await origWriteShell(snap);
    };
    setOfflineCacheBackend(mem);

    const inFlight = writeShellCacheNow("hub-a", [sess("s1")], "s1");
    scheduleShellCacheWrite("hub-b", [sess("s2")], "s2");
    const clearing = clearAllOfflineCache();
    gate.resolve();
    await Promise.all([inFlight, clearing]);

    expect(mem.shells.size).toBe(0);
    expect(await readShellCache("hub-a")).toBeNull();
    expect(await readShellCache("hub-b")).toBeNull();
  });

  it("IndexedDB 遇临时 onblocked 不删库、不永久禁用，后续读写可自动重试建库", async () => {
    let openAttempts = 0;
    const deleteSpy = vi.fn();
    const fakeStore = {
      get: () => {
        const req = { result: undefined, onsuccess: null as (() => void) | null, onerror: null };
        queueMicrotask(() => req.onsuccess?.());
        return req as unknown as IDBRequest;
      },
    };
    const fakeDb = {
      onversionchange: null as (() => void) | null,
      close: vi.fn(),
      transaction: () => ({ objectStore: () => fakeStore }),
    } as unknown as IDBDatabase;
    const fakeFactory = {
      open: () => {
        openAttempts += 1;
        const req = {
          result: fakeDb,
          error: null,
          onupgradeneeded: null as (() => void) | null,
          onsuccess: null as (() => void) | null,
          onerror: null as (() => void) | null,
          onblocked: null as (() => void) | null,
        };
        queueMicrotask(() => (openAttempts === 1 ? req.onblocked?.() : req.onsuccess?.()));
        return req as unknown as IDBOpenDBRequest;
      },
      deleteDatabase: (...args: unknown[]) => {
        deleteSpy(...args);
        const req = { onsuccess: null as (() => void) | null, onerror: null, onblocked: null };
        queueMicrotask(() => req.onsuccess?.());
        return req as unknown as IDBOpenDBRequest;
      },
    } as unknown as IDBFactory;

    const idbBackend = createIndexedDbBackend(fakeFactory, "test-blocked-db", 2);
    expect(await idbBackend.readShell("hub-a")).toBeNull();
    expect(deleteSpy).not.toHaveBeenCalled();
    expect(openAttempts).toBe(1);
    expect(await idbBackend.readShell("hub-a")).toBeNull();
    expect(openAttempts).toBe(2);
    expect(deleteSpy).not.toHaveBeenCalled();
  });
});

describe("二、状态层 P1/P2 与 Bridge 契约对齐", () => {
  it("decide / answer 返回 Promise<boolean>（成功 true、失败/锁冲突 false），loadPending 补齐 tool/items/deferred", async () => {
    const gate = deferred<Reply>();
    let failNext = false;
    const { bridge } = createTestBridge({
      invoke: async (_hubId, cmd) => {
        if (cmd.type === "respond_approval") {
          if (failNext) throw { code: "timeout", detail: "超时" };
          return gate.promise;
        }
        if (cmd.type === "respond_question") {
          if (failNext) throw { code: "disconnected", detail: "已断开" };
          return { type: "ok" };
        }
        if (cmd.type === "list_pending") {
          return {
            type: "pending",
            approvals: [
              {
                id: "ap-1",
                session_id: "s1",
                tool_name: "shell_exec",
                summary: "npm test",
                detail: "运行测试",
                created_at: 10,
              },
            ],
            questions: [
              {
                id: "q-1",
                session_id: "s1",
                items: [
                  {
                    id: "i1",
                    prompt: "选框架",
                    options: [
                      { id: "o1", label: "React" },
                      { id: "o2", label: "Vue" },
                    ],
                    multi_select: true,
                  },
                  { id: "i2", prompt: "备注", options: [], multi_select: false },
                ],
                deferred: true,
                awaiting_parent: false,
                created_at: 20,
              },
            ],
          };
        }
        return { type: "ok" };
      },
    });
    setBridge(bridge);
    useMesh.setState({ hubId: "hub-a", connection: testConnectedState("hub-a", "Hub A") });

    // 审批防重入锁：并发第二次返回 false，第一次成功后返回 true
    const first = decide("s1", "ap-1", "allow");
    const duplicate = decide("s1", "ap-1", "allow");
    expect(await duplicate).toBe(false);
    gate.resolve({ type: "ok" });
    expect(await first).toBe(true);

    // 失败返回 false，成功返回 true
    failNext = true;
    expect(await decide("s1", "ap-2", "deny")).toBe(false);
    expect(await answer("s1", "q-1", "答案")).toBe(false);
    failNext = false;
    expect(await answer("s1", "q-1", "答案")).toBe(true);

    // loadPending 完整保留 tool、items（含 multi_select）与 deferred
    const pending = await loadPending();
    const qItem = pending.find((x) => x.kind === "question");
    const aItem = pending.find((x) => x.kind === "approval");
    expect(aItem?.kind === "approval" && aItem.tool).toBe("shell_exec");
    expect(qItem?.kind === "question" && qItem.deferred).toBe(true);
    expect(qItem?.kind === "question" && qItem.items).toHaveLength(2);
    expect(qItem?.kind === "question" && qItem.items[0]?.multi_select).toBe(true);
  });

  it("离线水合代际阻止晚到快照覆盖 waiting_approval 空位，hydrateHubOffline 过滤已归档会话", async () => {
    const cacheGate = deferred<void>();
    const mem = createMemoryOfflineCacheBackend();
    const cachedTl = {
      ...foldEvents(
        [env(1, "s1", { type: "user_message", text: "旧离线消息", images: [] })],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    await writeTimelineCacheNow("hub-a", "s1", cachedTl);
    const origReadTl = mem.readTimeline;
    mem.readTimeline = async (h, s) => {
      await cacheGate.promise;
      return origReadTl(h, s);
    };
    setOfflineCacheBackend(mem);

    const detailGate = deferred<Reply>();
    const { bridge } = createTestBridge({
      invoke: async () => detailGate.promise,
    });
    setBridge(bridge);
    const s1Idle = sess("s1", "主会话", { status: "idle" });
    useMesh.setState({
      hubId: "hub-a",
      sessions: [s1Idle],
      activeId: "s1",
      connection: testConnectedState("hub-a", "Hub A"),
    });

    const loadP = ensureLoaded("s1");
    // 期间重连恢复列表把 s1 标为 waiting_approval 并清空时间线，作废该会话旧离线水合
    restoreSessionList([sess("s1", "主会话", { status: "waiting_approval", updated_at: 999 })]);
    cacheGate.resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(useMesh.getState().timelines.s1).toBeUndefined();

    detailGate.resolve({
      type: "session_detail",
      session: sess("s1", "主会话", { status: "waiting_approval", updated_at: 999 }),
      events: [],
      has_more: false,
      pending_approvals: [],
      pending_questions: [],
      queue: [],
    });
    await loadP;

    // hydrateHubOffline 跳过已归档的 lastActiveId
    const mem2 = createMemoryOfflineCacheBackend();
    setOfflineCacheBackend(mem2);
    await writeShellCacheNow("hub-a", [sess("s-arch", "已归档", { archived: true })], "s-arch");
    await writeTimelineCacheNow("hub-a", "s-arch", cachedTl);
    useMesh.setState({ hubId: "hub-a", sessions: [], activeId: null, timelines: {} });
    await hydrateHubOffline("hub-a", currentHubEpoch());
    expect(useMesh.getState().activeId).toBeNull();
    expect(useMesh.getState().timelines["s-arch"]).toBeUndefined();
  });

  it("草稿清理不吞他 Hub 待写草稿、外部改写按 updatedAt 合并，且 offDraftSync 清理消失键", async () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(10_000);
      persistHubDraft("hub-a", "s1", "首写立落盘");
      vi.setSystemTime(10_050);
      // 窗口内写入进入防抖队列（未落盘）
      persistHubDraft("hub-b", "s2", "待落盘草稿 B");
      // 清理不存在的 hub-c 不得取消 hub-b 的待落盘定时器
      clearPersistedDraftsForHub("hub-c");

      // 模拟外部标签页改写 storage（含较旧的 hub-b 和新增的 hub-ext）
      window.localStorage.setItem(
        "meshagent:drafts:v1",
        JSON.stringify({
          "hub-a": { s1: { text: "首写立落盘", updatedAt: 10_000 } },
          "hub-b": { s2: { text: "外部旧草稿", updatedAt: 10_010 } },
          "hub-ext": { s9: { text: "外部新草稿", updatedAt: 10_020 } },
        }),
      );
      vi.advanceTimersByTime(200);
      flushPersistedDrafts();

      expect(loadPersistedHubDraft("hub-b", "s2")).toBe("待落盘草稿 B");
      expect(loadPersistedHubDraft("hub-ext", "s9")).toBe("外部新草稿");
    } finally {
      vi.useRealTimers();
    }
  });

  it("timelineCache 溢出立置 loaded=false、visibilitychange 隐藏上报 null、全局 Toast 封顶 3 条且失败不撤回", async () => {
    const base = { ...EMPTY_TIMELINE, loaded: true };
    const overflow = Array.from({ length: 260 }, (_, i) =>
      env(i + 1, "bg", { type: "text_delta", text: "x" }),
    );
    const next = applyTimelineBatch("bg", base, overflow, false);
    expect(next.loaded).toBe(false);
    expect(next.loadingMore).toBe(false);

    // bindActiveSessionSync 在 visibilitychange -> hidden=true 时清空活跃会话
    const syncSpy = vi.fn(async () => undefined);
    const { bridge } = createTestBridge({
      capabilities: { nativeBackgroundNotify: true },
      syncActiveSession: syncSpy,
    });
    useMesh.setState({ hubId: "hub-a", activeId: "s1", mode: "chat", narrowView: "chat" });
    const offSync = bindActiveSessionSync(bridge);
    expect(syncSpy).toHaveBeenLastCalledWith({ hubId: "hub-a", sessionId: "s1" });
    setDocHidden(true);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(syncSpy).toHaveBeenLastCalledWith(null);
    offSync();

    // 全局 Toast 封顶 3 条（普通 + 通知合并计数），且导航返回 false 时不撤回通知 Toast
    let navResult = false;
    setNotifyToastNavigator(() => navResult);
    const emitNotify = (title: string, sid: string, kind: "done" | "approval", extra: { turnId?: string; requestId?: string }) =>
      showNotifyToast(
        { title, kind, error: null, away: true, target: { hubId: "hub-a", sessionId: sid, kind, ...extra } },
        kind === "done" ? "已完成" : "等待审批",
      );
    emitNotify("会话 A", "sa", "done", { turnId: "t1" });
    emitNotify("会话 B", "sb", "done", { turnId: "t2" });
    toast("普通提示 1");
    toast("普通提示 2");
    toast("普通提示 3");
    expect(useMesh.getState().toasts.length).toBeLessThanOrEqual(3);

    clearAllNotifyToasts();
    useMesh.setState({ toasts: [] });
    emitNotify("目标会话", "sc", "approval", { requestId: "req-1" });
    const firstToast = useMesh.getState().toasts[0];
    firstToast?.action?.onClick();
    expect(activeNotifyToastKeys()).toHaveLength(1);
    navResult = true;
    firstToast?.action?.onClick();
    expect(activeNotifyToastKeys()).toHaveLength(0);
    expect(idleCountdownText("idle", 0, 5000, 1, "compact")).toContain("5s");
  });

  it("Bridge 常量一致、mock 版本跟随 server.version，且无关 Hub 的 stream_lagged 不触发重载", async () => {
    expect(BRIDGE_EVENT_CHANNEL).toBe("mesh://bridge-event");
    const mock = createMockBridge();
    const upd = await mock.getUpdateState();
    expect(upd.current).not.toBe("0.1.0");

    const hubA: HubEntry = testHub("hub-a", "Hub A");
    let listCalls = 0;
    const t = createTestBridge({
      listHubs: async () => [hubA],
      connect: async (hubId) =>
        t.emit({ kind: "state_changed", hubId, connection: testConnectedState(hubId, "Hub A") }),
      getHubState: async (hubId) => testConnectedState(hubId, "Hub A"),
      invoke: async (_hubId, cmd) => {
        if (cmd.type === "list_sessions") {
          listCalls += 1;
          return { type: "sessions", sessions: [sess("s1")] };
        }
        if (cmd.type === "get_hub_settings") return { type: "hub_settings", ...testHubSettings("Hub A") };
        if (cmd.type === "list_providers") return { type: "providers", providers: [] };
        if (cmd.type === "list_links") return { type: "links", links: [] };
        if (cmd.type === "list_external_mcps") return { type: "external_mcps", servers: [] };
        if (cmd.type === "probe_provider_quotas") return { type: "quotas", quotas: [] };
        return { type: "ok" };
      },
    });
    const stop = startConnection(t.bridge);
    try {
      await waitFor(() => expect(listCalls).toBe(1));
      useMesh.setState({ timelines: { s1: { ...EMPTY_TIMELINE, loaded: true } } });

      // 另一台 Hub 漏帧：忽略，不触发当前 Hub 重载
      t.emit({ kind: "stream_lagged", hubId: "hub-other" });
      expect(useMesh.getState().timelines.s1?.loaded).toBe(true);
      expect(listCalls).toBe(1);

      // 当前 Hub 漏帧：触发原地标 stale 并重拉
      t.emit({ kind: "stream_lagged", hubId: "hub-a" });
      expect(useMesh.getState().timelines.s1?.loaded).toBe(false);
      await waitFor(() => expect(listCalls).toBe(2));

      // offDraftSync 同步清理从 state.drafts 移除的键
      persistHubDraft("hub-a", "s-del", "旧文本");
      flushPersistedDrafts();
      useMesh.setState((s) => ({
        drafts: { "s-del": { text: "旧文本", images: [] } },
        focusTick: s.focusTick + 1,
      }));
      useMesh.setState((s) => ({ drafts: {}, focusTick: s.focusTick + 1 }));
      flushPersistedDrafts();
      expect(loadPersistedHubDraft("hub-a", "s-del")).toBe("");
    } finally {
      stop();
    }
  });
});

describe("三、纯展示组件 Portal、焦点陷阱与 ARIA 键盘导航", () => {
  it("Dialog 与 Lightbox 统一 Portal 到 document.body 并约束 Tab 焦点陷阱", () => {
    const trigger = document.createElement("button");
    trigger.textContent = "外层触发器";
    document.body.appendChild(trigger);
    trigger.focus();

    const { container, unmount } = render(
      <Dialog title="测试弹窗" onClose={() => undefined}>
        <button type="button">内部按钮</button>
      </Dialog>,
    );
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    const dlg = document.body.querySelector('[role="dialog"]') as HTMLElement;
    expect(dlg).not.toBeNull();
    expect(dlg.contains(document.activeElement)).toBe(true);

    const innerBtn = screen.getByRole("button", { name: "内部按钮" });
    innerBtn.focus();
    fireEvent.keyDown(document, { key: "Tab" });
    expect(dlg.contains(document.activeElement)).toBe(true);

    unmount();
    expect(document.activeElement).toBe(trigger);

    const lb = render(<Lightbox src="data:image/png;base64,QUFB" onClose={() => undefined} />);
    expect(lb.container.querySelector('[role="dialog"]')).toBeNull();
    const lbEl = document.body.querySelector('[aria-label="图片预览"]') as HTMLElement;
    expect(lbEl).not.toBeNull();
    expect(lbEl.contains(document.activeElement)).toBe(true);
    lb.unmount();
    trigger.remove();
  });

  it("QuestionCard 支持跨平台 altKeyLabel，QuestionStepper 补齐 tabpanel 关联与方向键切换", () => {
    const view = render(
      <QuestionCard
        prompt="选择部署方式"
        options={[{ id: "o1", label: "本地" }]}
        answer={null}
        by="human"
        cancelled={false}
        altKeyLabel="Alt+"
      />,
    );
    const input = screen.getByPlaceholderText("其他回答");
    fireEvent.focus(input);
    expect(view.container.querySelector("kbd")?.textContent).toBe("Alt+1");
    view.unmount();

    const onDraft = vi.fn();
    const draft: QuestionDraftState = { step: 0, picked: {}, customs: {}, singleDraft: "" };
    render(
      <QuestionStepper
        items={[
          { id: "q1", prompt: "第一题", options: [], multi_select: false },
          { id: "q2", prompt: "第二题", options: [], multi_select: false },
        ]}
        draft={draft}
        onDraftChange={onDraft}
        submitting={false}
        onSubmit={() => undefined}
        altKeyLabel="⌥"
      />,
    );
    const tabs = screen.getAllByRole("tab");
    const panel = screen.getByRole("tabpanel");
    expect(tabs[0]?.getAttribute("aria-controls")).toBe(panel.id);
    fireEvent.keyDown(tabs[0]!, { key: "ArrowRight" });
    expect(onDraft).toHaveBeenCalledWith({ step: 1 });
  });

  it("SearchableSelect 在 Dialog 内按 Tab 归还 triggerRef 焦点再关闭，并关联 ARIA 属性", () => {
    render(
      <Dialog title="配置" onClose={() => undefined}>
        <SearchableSelect
          value="a"
          groups={[
            {
              options: [
                { value: "a", label: "选项甲" },
                { value: "b", label: "选项乙" },
              ],
            },
          ]}
        />
      </Dialog>,
    );
    const trigger = screen.getByRole("button", { name: "选项甲" });
    fireEvent.click(trigger);

    const combo = screen.getByRole("combobox");
    const listbox = screen.getByRole("listbox");
    expect(trigger.getAttribute("aria-controls")).toBe(listbox.id);
    expect(combo.getAttribute("aria-controls")).toBe(listbox.id);
    expect(combo.getAttribute("aria-activedescendant")).toBeTruthy();

    fireEvent.keyDown(combo, { key: "Tab" });
    expect(screen.queryByRole("listbox")).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });
});
