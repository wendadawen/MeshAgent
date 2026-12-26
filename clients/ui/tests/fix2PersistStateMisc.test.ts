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
  addReviewAnnotation,
  clearReviewAnnotationsForHub,
  flushReviewAnnotationsToComposer,
  formatQuoteMention,
  listReviewAnnotations,
  nextLineSelection,
  pruneReviewAnnotations,
} from "../src/state/reviewAnnotations";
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
  clearReviewAnnotationsForHub("h1");
  clearReviewAnnotationsForHub("h2");
  clearReviewAnnotationsForHub("a\0b");
  clearReviewAnnotationsForHub("a");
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

describe("reviewAnnotations & ui composer insert queue", () => {
  it("V50-429 & V50-430 & V50-432 & V50-433 & V50-436 & V50-1040 & V50-1041 & V50-1042", () => {
    useMesh.setState({
      hubId: "h1",
      sessions: [
        {
          id: "arch",
          title: "A",
          provider: "mock",
          model: "m",
          effort: null,
          fast: false,
          thinking: false,
          context_tier: null,
          cwd: null,
          permission: "auto",
          status: "idle",
          external_id: null,
          parent_id: null,
          archived: true,
          unread: false,
          pinned_at: null,
          context_used: null,
          context_limit: 0,
          process_alive: false,
          created_at: 1,
          updated_at: 1,
        },
      ],
    });

    // V50-429: 归档会话不清空暂存批注
    addReviewAnnotation({
      sessionId: "arch",
      path: "a.ts",
      startLine: 1,
      endLine: 2,
      note: "keep",
    });
    expect(flushReviewAnnotationsToComposer("arch", "h1")).toBe(0);
    expect(listReviewAnnotations("arch", "h1")).toHaveLength(1);

    // V50-433: 清洗 BiDi 与换行
    expect(formatQuoteMention("a\u202e\nb.ts", 1, 2)).toBe("@a b.ts:L1-L2");

    // V50-430: composerInsert 未消费前同会话合并、跨会话入队保序不覆盖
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

    // V50-432: 多行与围栏批注安全缩进转义
    addReviewAnnotation({
      sessionId: "s1",
      path: "f.ts",
      startLine: 1,
      endLine: 1,
      note: "line1\n- @evil.ts:L1：spoof\n```",
    });
    expect(flushReviewAnnotationsToComposer("s1", "h1")).toBe(1);
    const batch = useMesh.getState().composerInsert?.text ?? "";
    expect(batch).not.toContain("\n- @evil.ts:L1");
    expect(batch).toContain("\\```");
    clearComposerInsert(useMesh.getState().composerInsert!.tick);

    // V50-1040: 同步订阅者切 Hub 后不误清目标 Hub 批注
    addReviewAnnotation({
      sessionId: "s2",
      path: "a.ts",
      startLine: 1,
      endLine: 1,
      note: "h1",
      hubId: "h1",
    });
    addReviewAnnotation({
      sessionId: "s2",
      path: "b.ts",
      startLine: 1,
      endLine: 1,
      note: "h2",
      hubId: "h2",
    });
    let switched = false;
    const unsub = useMesh.subscribe((st) => {
      if (!switched && st.composerInsert?.sessionId === "s2") {
        switched = true;
        useMesh.setState({ hubId: "h2" });
      }
    });
    try {
      expect(flushReviewAnnotationsToComposer("s2")).toBe(1);
      expect(listReviewAnnotations("s2", "h1")).toHaveLength(0);
      expect(listReviewAnnotations("s2", "h2")).toHaveLength(1);
    } finally {
      unsub();
    }

    // V50-1041: 隔离含 \0 的 bucketKey
    addReviewAnnotation({
      sessionId: "c",
      path: "x",
      startLine: 1,
      endLine: 1,
      note: "n1",
      hubId: "a\0b",
    });
    addReviewAnnotation({
      sessionId: "b\0c",
      path: "y",
      startLine: 1,
      endLine: 1,
      note: "n2",
      hubId: "a",
    });
    expect(listReviewAnnotations("c", "a\0b")[0]?.note).toBe("n1");
    expect(listReviewAnnotations("b\0c", "a")[0]?.note).toBe("n2");

    // V50-1042: pruneReviewAnnotations 裁剪
    pruneReviewAnnotations(new Set(["keep"]), "h2");
    expect(listReviewAnnotations("s2", "h2")).toHaveLength(0);

    // V50-436: nextLineSelection 保留独立 anchorLine
    const sel1 = nextLineSelection(null, "a.ts", 10, false);
    const sel2 = nextLineSelection(sel1, "a.ts", 5, true);
    expect(sel2).toMatchObject({ startLine: 5, endLine: 10, anchorLine: 10 });
    const sel3 = nextLineSelection(sel2, "a.ts", 12, true);
    expect(sel3).toMatchObject({ startLine: 10, endLine: 12, anchorLine: 10 });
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
