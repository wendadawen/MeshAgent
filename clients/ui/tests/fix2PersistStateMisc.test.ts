import { afterEach, describe, expect, it, vi } from "vitest";
import type { ClientBridge } from "../src/bridge/interface";
import { BACK_PRIORITY, dispatchBack, registerBackHandler } from "../src/state/back";
import { normalizeModelPrefs } from "../src/state/modelPrefs";
import {
  afterNextPaint,
  addPendingSend,
  clearAllPendingSends,
  hasPendingSends,
} from "../src/state/pendingSends";
import {
  clearQueueHeld,
  clearQueueSession,
  isQueueHeld,
  pruneQueueMeta,
  setQueueHeld,
} from "../src/state/queueMeta";
import { useMesh } from "../src/state/store";
import { clearComposerInsert, draftOf, insertToComposer, openWorkspaceTab } from "../src/state/ui";
import {
  checkForUpdates,
  initUpdater,
  installUpdate,
  onUpdateEvent,
  stopUpdater,
  useUpdater,
} from "../src/state/updater";

const deferred = <T = void>() => {
  let resolve!: (v: T | PromiseLike<T>) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
};

afterEach(() => {
  stopUpdater();
  clearAllPendingSends();
  clearQueueHeld();
  useMesh.setState({ hubId: null, sessions: [], composerInsert: null, panels: {}, drafts: {} });
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("updater hardening", () => {
  it("V50-020 & V50-416: 迟到 check 回包不覆盖 downloading 态；ready 态清除 dismissedVersion", async () => {
    const checkGate = deferred<{ status: "up_to_date"; current: string }>();
    const installGate = deferred<void>();
    const bridge = {
      capabilities: {
        platform: "macos" as const,
        canStartLocalHub: true,
        canNativeNotify: true,
        nativeBackgroundNotify: false,
        canManageBatteryOptimization: false,
        canAutoUpdate: true,
        canScanQr: false,
        hasHardwareKeyboard: true,
      },
      getUpdateConfig: async () => ({ mode: "auto" as const, customUrl: "", autoCheck: false }),
      getUpdateState: async () => ({ status: "idle" as const, current: "0.8.50" }),
      checkUpdate: () => checkGate.promise,
      installUpdate: () => installGate.promise,
    } as unknown as ClientBridge;

    await initUpdater(bridge);
    const checking = checkForUpdates();
    onUpdateEvent({ status: "downloading", current: "0.8.50", version: "0.8.51", percent: 10 });
    const installing = installUpdate();
    checkGate.resolve({ status: "up_to_date", current: "0.8.50" });
    await checking;
    expect(useUpdater.getState().state.status).toBe("downloading");
    installGate.resolve();
    await installing;

    useUpdater.setState({ dismissedVersion: "0.8.51" });
    onUpdateEvent({ status: "ready", current: "0.8.50", version: "0.8.51", notes: null });
    expect(useUpdater.getState().dismissedVersion).toBeNull();
  });
});

describe("back stack hardening", () => {
  it("V50-337: data-mesh-popover 包裹 role='dialog' 时优先关闭浮层不穿透关 modal", () => {
    const pop = document.createElement("div");
    pop.setAttribute("data-mesh-popover", "");
    const dlg = document.createElement("div");
    dlg.setAttribute("role", "dialog");
    pop.appendChild(dlg);
    document.body.appendChild(pop);

    const onKey = (ev: KeyboardEvent) => {
      if (ev.key === "Escape") {
        ev.preventDefault();
        pop.remove();
      }
    };
    document.addEventListener("keydown", onKey);
    const modalHandler = vi.fn(() => true);
    const off = registerBackHandler(modalHandler, BACK_PRIORITY.modal);
    try {
      expect(dispatchBack()).toBe(true);
      expect(modalHandler).not.toHaveBeenCalled();
    } finally {
      off();
      document.removeEventListener("keydown", onKey);
      pop.remove();
    }
  });

  it("V50-998: 不响应 Escape 的浮层不锁死返回键；跨容器 body 背景浮层不压过 #root modal", () => {
    const root = document.createElement("div");
    const rootDialog = document.createElement("div");
    rootDialog.setAttribute("role", "dialog");
    root.appendChild(rootDialog);
    const bgPop = document.createElement("div");
    bgPop.setAttribute("data-mesh-popover", "");
    document.body.appendChild(root);
    document.body.appendChild(bgPop);

    const modalHandler = vi.fn(() => true);
    const off = registerBackHandler(modalHandler, BACK_PRIORITY.modal);
    try {
      expect(dispatchBack()).toBe(true);
      expect(modalHandler).toHaveBeenCalledTimes(1);
    } finally {
      off();
      root.remove();
      bgPop.remove();
    }

    // 浮层不处理 Escape 时回退执行下层返回处理器，不锁死返回键
    const stubPop = document.createElement("div");
    stubPop.setAttribute("data-ss-pop", "");
    document.body.appendChild(stubPop);
    const viewHandler = vi.fn(() => true);
    const offView = registerBackHandler(viewHandler, BACK_PRIORITY.view);
    try {
      expect(dispatchBack()).toBe(true);
      expect(viewHandler).toHaveBeenCalledTimes(1);
    } finally {
      offView();
      stubPop.remove();
    }
  });
});

describe("ui composer insert queue", () => {
  it("V50-430: composerInsert 未消费前同会话合并、跨会话入队保序不覆盖", () => {
    insertToComposer("s1", "first");
    insertToComposer("s1", "second");
    insertToComposer("s-other", "third");
    const first = useMesh.getState().composerInsert;
    expect(first?.text).toBe("first\nsecond");
    clearComposerInsert(first!.tick);
    const other = useMesh.getState().composerInsert;
    expect(other?.sessionId).toBe("s-other");
    expect(other?.text).toBe("third");
    clearComposerInsert(other!.tick);
    expect(useMesh.getState().composerInsert).toBeNull();
  });
});

describe("modelPrefs, ui, pendingSends, queueMeta", () => {
  it("V50-513 & V50-892: cleanModelPref 保留 context_tier 大小写并严格校验布尔值", () => {
    const prefs = normalizeModelPrefs({
      by_provider: {
        claude: {
          model: "m1",
          context_tier: "1M",
          fast: "false" as unknown as boolean,
          thinking: "false" as unknown as boolean,
        },
      },
    });
    expect(prefs.by_provider.claude?.context_tier).toBe("1M");
    expect(prefs.by_provider.claude?.fast).toBe(false);
    expect(prefs.by_provider.claude?.thinking).toBe(false);
  });

  it("V50-888 & V50-026: ui draftOf/openWorkspaceTab 防护原型键", () => {
    expect(draftOf("constructor")).toEqual({ text: "", images: [] });
    expect(() => openWorkspaceTab("toString", "git")).not.toThrow();
  });

  it("V50-017 & V50-027 & V50-316: pendingSends 原型隔离与 afterNextPaint 取消挂起 rAF", async () => {
    expect(hasPendingSends("constructor")).toBe(false);
    expect(() =>
      addPendingSend({ key: "k1", sessionId: "constructor", text: "hi", images: [], ts: 1 }),
    ).not.toThrow();

    vi.useFakeTimers();
    const cancelRaf = vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => undefined);
    vi.spyOn(window, "requestAnimationFrame").mockReturnValue(42);
    const p = afterNextPaint();
    await vi.advanceTimersByTimeAsync(70);
    await p;
    expect(cancelRaf).toHaveBeenCalledWith(42);
  });

  it("V50-163 & V50-164: queueMeta 提供 clearQueueSession 与 pruneQueueMeta", () => {
    setQueueHeld("s1", true, 5);
    setQueueHeld("s2", true, 6);
    clearQueueSession("s1");
    expect(isQueueHeld("s1")).toBe(false);
    pruneQueueMeta(new Set());
    expect(isQueueHeld("s2")).toBe(false);
  });
});
