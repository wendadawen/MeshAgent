// 核心通用组件与运行时基础设施回归测试：ErrorBoundary、错误格式化、额度钳位、基础控件、虚拟窗口、钩子与状态清理。

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { useRef, useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { useCopyFeedback, useKeyedLock, useSubmitLock } from "../src/components/asyncHooks";
import { ProgressBar, Segmented } from "../src/components/controls";
import { ErrorBoundary, formatBoundaryError } from "../src/components/ErrorBoundary";
import { Popover } from "../src/components/overlays";
import { QuotaBuckets } from "../src/views/sidebar/QuotaStrip";
import { useVirtualWindow } from "../src/components/useVirtualWindow";
import { formatFileMention, normalizeQuotaPercent, safeBidiText } from "../src/lib/format";
import { ERROR_MESSAGES } from "../src/protocol";
import { BACK_PRIORITY, dispatchBack, registerBackHandler } from "../src/state/back";
import { errorLine, errorText, reportError, toError } from "../src/state/errors";
import { runIngest, runRestoreSessionList } from "../src/state/ingest";
import {
  addPendingSend,
  clearAllPendingSends,
  clearPendingSendsForSession,
  hasPendingSends,
} from "../src/state/pendingSends";
import { PANEL_WIDTH_MAX } from "../src/state/prefs";
import {
  clearQuestionDraftsForSession,
  getQuestionDraft,
  patchQuestionDraft,
  resetQuestionDraftsForTest,
} from "../src/state/questionDrafts";
import { clearQueueHeld, getQueueSeq, isQueueHeld, setQueueHeld } from "../src/state/queueMeta";
import { createEmptyHubState, loadingBuffers, useMesh } from "../src/state/store";
import type { Session } from "../src/state/types";
import {
  useDismiss,
  useHubActionLock,
  useHubSlotGuard,
  useModalBack,
  useNow,
  useScheduledText,
} from "../src/views/hooks";
import { summarizeQuotaStrip } from "../src/views/sidebar/QuotaStrip";
import { testConnectedState } from "./fixtures/bridge";

function setDocumentHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    value: hidden ? "hidden" : "visible",
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

const mkSession = (id: string, updated_at: number, archived = false) =>
  makeSession({ id, title: id, provider: "codex", model: "m1", updated_at, archived });

beforeEach(() => {
  vi.useRealTimers();
  clearAllPendingSends();
  clearQueueHeld();
  resetQuestionDraftsForTest();
  loadingBuffers.clear();
  useMesh.setState({
    ...createEmptyHubState(),
    hubId: "hub-1",
    connection: testConnectedState("hub-1", "Test Hub", { latestSeq: 10, latencyMs: 5 }),
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  setDocumentHidden(false);
  clearAllPendingSends();
  clearQueueHeld();
  resetQuestionDraftsForTest();
});

describe("ErrorBoundary 与异常格式化回归", () => {
  it("无原型循环对象、普通循环对象、抛错 getter、协议 ErrorPayload 与原始值均安全兜底", () => {
    const nullProto = Object.create(null) as Record<string, unknown>;
    nullProto.tag = "broken";
    nullProto.self = nullProto;
    const nullText = formatBoundaryError(nullProto);
    expect(nullText).toContain("broken");
    expect(nullText).toContain("[循环引用]");
    expect(nullText).not.toBe("[object Object]");

    const circular: Record<string, unknown> = { label: "loop" };
    circular.self = circular;
    expect(formatBoundaryError(circular)).toContain("[循环引用]");

    const throwingGetter = {};
    Object.defineProperty(throwingGetter, "message", {
      get: () => {
        throw new Error("boom");
      },
    });
    expect(formatBoundaryError(throwingGetter)).toBe("未知渲染错误");

    const badErr = new Error("unused");
    Object.defineProperty(badErr, "message", {
      get: () => {
        throw new Error("boom");
      },
    });
    expect(formatBoundaryError(badErr)).toBe("Error");

    const payloadText = formatBoundaryError({ code: "not_found", detail: "sess-123" });
    expect(payloadText).toBe(`${ERROR_MESSAGES.not_found}：sess-123`);
    expect(payloadText).not.toContain('"code"');

    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    for (const tc of [
      { value: nullProto, expected: /\[循环引用\]/ },
      { value: "", expected: "未知渲染错误" },
      { value: null, expected: "未知渲染错误" },
      { value: 0, expected: "0" },
      { value: "连接被重置", expected: "连接被重置" },
    ]) {
      function Boom(): null {
        throw tc.value;
      }
      const view = render(
        <ErrorBoundary>
          <Boom />
        </ErrorBoundary>,
      );
      expect(view.getByRole("alert")).toBeTruthy();
      expect(view.getByText(tc.expected)).toBeTruthy();
      view.unmount();
    }
    expect(errSpy).toHaveBeenCalled();
  });

  it("ErrorBoundary onReset 恢复渲染；state/errors 容错抛错 getter、localHost 与代理对截断", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    useMesh.setState({
      ...createEmptyHubState(),
      sessions: [{ id: "bad", title: "坏会话" } as Session],
      activeId: "bad",
    });
    function Guarded() {
      if (useMesh((s) => s.sessions).some((s) => s.id === "bad"))
        throw new Error("corrupt session");
      return <div>已恢复</div>;
    }
    const view = render(
      <ErrorBoundary onReset={() => useMesh.setState({ ...createEmptyHubState(), activeId: null })}>
        <Guarded />
      </ErrorBoundary>,
    );
    expect(view.getByText("corrupt session")).toBeTruthy();
    fireEvent.click(view.getByRole("button", { name: "重试恢复" }));
    expect(view.getByText("已恢复")).toBeTruthy();
    expect(errSpy).toHaveBeenCalled();

    const evil = {};
    for (const key of ["message", "code", "detail", "localHost"]) {
      Object.defineProperty(evil, key, {
        get: () => {
          throw new Error(`${key} boom`);
        },
      });
    }
    expect(() => toError(evil)).not.toThrow();
    expect(() => errorText(evil)).not.toThrow();
    expect(() => errorLine(evil)).not.toThrow();
    expect(() => reportError(evil)).not.toThrow();

    const localErr = {
      localHost: true,
      code: "future_local_code",
      detail: "permission denied",
      message: "本地权限被拒绝",
    };
    expect(errorText(localErr)).toBe("本地权限被拒绝");
    reportError(localErr);
    expect(useMesh.getState().toasts.at(-1)?.text).toBe("本地权限被拒绝");

    const parsed = toError(new Error("a".repeat(1999) + "😀" + "b".repeat(500)));
    expect(parsed.detail.endsWith("…")).toBe(true);
    expect(parsed.detail.length).toBeLessThanOrEqual(2001);
    expect(parsed.detail.includes("\uFFFD")).toBe(false);
  });
});

describe("额度钳位、基础控件、格式化与虚拟窗口回归", () => {
  it("额度百分比钳位 [0, 100]、ProgressBar NaN 归零、Segmented 键盘导航与 BiDi/真源常量", () => {
    expect(normalizeQuotaPercent(Number.NaN)).toBeNull();
    expect(normalizeQuotaPercent(Number.POSITIVE_INFINITY)).toBeNull();
    expect(normalizeQuotaPercent(-15)).toBe(0);
    expect(normalizeQuotaPercent(140)).toBe(100);
    expect(normalizeQuotaPercent(42)).toBe(42);
    expect(formatFileMention("dir/a\u202e\nb.ts", 3, 5)).toBe("@dir/a b.ts:L3-L5");
    expect(safeBidiText("report_\u202efdp.exe")).toBe("report_[U+202E]fdp.exe");
    expect(PANEL_WIDTH_MAX).toBe(1600);

    const qView = render(
      <QuotaBuckets
        zeroAt={5}
        lowAt={20}
        items={[
          { key: "nan", label: "坏值", remainingPercent: Number.NaN, resetText: null },
          { key: "neg", label: "负值", remainingPercent: -15, resetText: null },
          { key: "big", label: "超值", remainingPercent: 140, resetText: null },
        ]}
      />,
    );
    expect(qView.container.textContent).not.toContain("NaN%");
    expect(qView.container.textContent).toContain("暂不适用");
    expect(qView.container.textContent).toContain("剩余 0%");
    expect(qView.container.textContent).toContain("剩余 100%");
    qView.unmount();

    const summary = summarizeQuotaStrip([
      {
        provider: "codex",
        logged_in: true,
        stale: false,
        checked_at: Date.now(),
        plan_label: null,
        buckets: [
          { id: "7d_bad", label: "7天", remaining_percent: Number.NaN, resets_at: null },
          { id: "7d_big", label: "7天", remaining_percent: 140, resets_at: null },
        ],
      },
    ]);
    expect(summary.find((x) => x.provider === "codex")?.remaining).toBe(100);

    const pbView = render(<ProgressBar percent={Number.NaN} variant="thin" warnAt={80} />);
    expect(pbView.container.querySelectorAll("rect")[1]!.getAttribute("width")).toBe("0");
    pbView.unmount();

    const onChange = vi.fn();
    render(
      <Segmented
        value="a"
        options={[
          ["a", "甲"],
          ["b", "乙"],
          ["c", "丙"],
        ]}
        onChange={onChange}
      />,
    );
    const radios = screen.getAllByRole("radio");
    expect(radios[0]!.tabIndex).toBe(0);
    expect(radios[1]!.tabIndex).toBe(-1);
    radios[0]!.focus();
    fireEvent.keyDown(radios[0]!, { key: "ArrowRight" });
    expect(onChange).toHaveBeenCalledWith("b");
    expect(document.activeElement).toBe(radios[1]);
  });

  it("useVirtualWindow 守卫 rowHeight=0、count 缩减钳位、初始 count=0 与退出虚拟化清零 spacer", () => {
    const scroller = document.createElement("div");
    Object.defineProperty(scroller, "clientHeight", { value: 200, configurable: true });
    scroller.scrollTop = 5000;
    document.body.appendChild(scroller);
    const baseOpts = { rowHeight: 20, threshold: 20, overscan: 2, resolveScroller: () => scroller };
    try {
      const rBad = renderHook(() => useVirtualWindow({ ...baseOpts, count: 100, rowHeight: 0 }));
      expect(rBad.result.current.virtualized).toBe(false);
      expect(Number.isFinite(rBad.result.current.topPx)).toBe(true);

      const rShrink = renderHook(({ count }) => useVirtualWindow({ ...baseOpts, count }), {
        initialProps: { count: 300 },
      });
      rShrink.rerender({ count: 150 });
      expect(rShrink.result.current.end - rShrink.result.current.start).toBeGreaterThan(5);

      const rGrow = renderHook(
        ({ count }) => useVirtualWindow({ ...baseOpts, count, resolveScroller: () => null }),
        { initialProps: { count: 0 } },
      );
      rGrow.rerender({ count: 80 });
      expect(rGrow.result.current.end).toBeGreaterThan(5);

      function SpacerHarness({ count }: { count: number }) {
        const vw = useVirtualWindow({ ...baseOpts, count });
        return (
          <div>
            <div ref={vw.topSpacerRef} data-testid="top-sp" />
            <div ref={vw.bottomSpacerRef} data-testid="bot-sp" />
          </div>
        );
      }
      const sv = render(<SpacerHarness count={100} />);
      sv.rerender(<SpacerHarness count={5} />);
      expect(sv.getByTestId("top-sp").style.height).toBe("0px");
      expect(sv.getByTestId("bot-sp").style.height).toBe("0px");
    } finally {
      scroller.remove();
    }
  });
});

describe("asyncHooks / views/hooks / App 启动与 State 跨模块清理回归", () => {
  it("useSubmitLock/useKeyedLock 卸载或 reset 静默迟到错误；useCopyFeedback 单调序号防乱序", async () => {
    const onSubmitErr = vi.fn();
    let rejectSubmit!: (err: Error) => void;
    const subHook = renderHook(() => useSubmitLock(onSubmitErr));
    act(() =>
      subHook.result.current.run(
        () =>
          new Promise((_, r) => {
            rejectSubmit = r;
          }),
      ),
    );
    subHook.unmount();
    await act(async () => {
      rejectSubmit(new Error("late"));
      await Promise.resolve();
    });
    expect(onSubmitErr).not.toHaveBeenCalled();

    const onKeyErr = vi.fn();
    let rejectKey!: (err: Error) => void;
    const keyHook = renderHook(() => useKeyedLock(onKeyErr));
    act(() =>
      keyHook.result.current.run(
        "k1",
        () =>
          new Promise((_, r) => {
            rejectKey = r;
          }),
      ),
    );
    act(() => keyHook.result.current.reset());
    await act(async () => {
      rejectKey(new Error("stale"));
      await Promise.resolve();
    });
    expect(onKeyErr).not.toHaveBeenCalled();

    let resolveA!: (ok: boolean) => void;
    let resolveB!: (ok: boolean) => void;
    const onCopy = vi.fn((text: string) =>
      text === "A"
        ? new Promise<boolean>((r) => {
            resolveA = r;
          })
        : new Promise<boolean>((r) => {
            resolveB = r;
          }),
    );
    const { result } = renderHook(() => useCopyFeedback(onCopy));
    act(() => {
      result.current.copy("A");
      result.current.copy("B");
    });
    await act(async () => resolveB(false));
    expect(result.current.copied).toBe(false);
    await act(async () => resolveA(true));
    expect(result.current.copied).toBe(false);
  });

  it("useNow/useScheduledText 后台暂停与切 null 刷新、useDismiss 捕获与隔离、useModalBack/Lock/SlotGuard", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    const nowHook = renderHook(({ ms }: { ms: number | null }) => useNow(ms), {
      initialProps: { ms: 1000 as number | null },
    });
    const schedHook = renderHook(() =>
      useScheduledText(
        (now) => String(Math.floor(now / 1000)),
        () => 1000,
      ),
    );
    act(() => {
      setDocumentHidden(true);
      vi.advanceTimersByTime(10_000);
    });
    expect(nowHook.result.current).toBe(1_000_000);
    expect(schedHook.result.current).toBe("1000");
    act(() => setDocumentHidden(false));
    expect(nowHook.result.current).toBe(1_010_000);
    expect(schedHook.result.current).toBe("1010");
    vi.setSystemTime(1_015_000);
    nowHook.rerender({ ms: null });
    expect(nowHook.result.current).toBe(1_015_000);
    vi.useRealTimers();

    const [closeA, closeB] = [vi.fn(), vi.fn()];
    function TwoPopovers() {
      const refA = useRef<HTMLDivElement>(null);
      const refB = useRef<HTMLDivElement>(null);
      const [openA, setOpenA] = useState(true);
      const [openB, setOpenB] = useState(false);
      useDismiss(refA, openA, () => (closeA(), setOpenA(false)));
      useDismiss(refB, openB, () => (closeB(), setOpenB(false)));
      return (
        <div>
          <div ref={refA}>
            <button type="button" onClick={() => setOpenB(true)}>
              打开B
            </button>
            {openA ? <Popover placement="below-start">弹窗A内容</Popover> : null}
          </div>
          <div ref={refB}>
            {openB ? <Popover placement="below-start">弹窗B内容</Popover> : null}
          </div>
          <button type="button" onPointerDown={(e) => e.stopPropagation()}>
            阻断冒泡按钮
          </button>
        </div>
      );
    }
    const popView = render(<TwoPopovers />);
    fireEvent.click(screen.getByRole("button", { name: "打开B" }));
    fireEvent.pointerDown(screen.getByText("弹窗B内容"));
    expect(closeA).toHaveBeenCalledTimes(1);
    expect(closeB).not.toHaveBeenCalled();
    fireEvent.pointerDown(screen.getByRole("button", { name: "阻断冒泡按钮" }));
    expect(closeB).toHaveBeenCalledTimes(1);
    popView.unmount();

    const onPointerDown = vi.fn();
    document.addEventListener("pointerdown", onPointerDown);
    const menu = document.createElement("div");
    menu.setAttribute("data-mesh-popover", "");
    menu.setAttribute("role", "menu");
    document.body.appendChild(menu);
    const onModalClose = vi.fn();
    const offLower = registerBackHandler(() => true, BACK_PRIORITY.modal);
    try {
      const modalHook = renderHook(
        ({ open }) => useModalBack(onModalClose, open, BACK_PRIORITY.lightbox),
        { initialProps: { open: false } },
      );
      modalHook.rerender({ open: true });
      expect([
        onPointerDown.mock.calls.length,
        dispatchBack(),
        onModalClose.mock.calls.length,
      ]).toEqual([1, true, 1]);
      modalHook.unmount();
    } finally {
      offLower();
      document.removeEventListener("pointerdown", onPointerDown);
      menu.remove();
    }

    const onLockErr = vi.fn();
    const lockHook = renderHook(() => useHubActionLock<"save">(onLockErr));
    await act(async () =>
      lockHook.result.current.run("save", () => Promise.reject(new Error("boom"))),
    );
    expect([onLockErr.mock.calls.length, lockHook.result.current.busy]).toEqual([1, false]);

    const slotHook = renderHook(({ id }) => useHubSlotGuard(id), { initialProps: { id: "hub-1" } });
    const isAlive = slotHook.result.current.begin("load");
    expect(isAlive()).toBe(true);
    slotHook.rerender({ id: "hub-2" });
    expect(isAlive()).toBe(false);

    expect(BACK_PRIORITY.lightbox).toBeGreaterThan(BACK_PRIORITY.modal);
    const closed: string[] = [];
    let offLb: (() => void) | null = null;
    offLb = registerBackHandler(
      () => (closed.push("lightbox"), offLb?.(), true),
      BACK_PRIORITY.lightbox,
    );
    const offDlg = registerBackHandler(() => (closed.push("dialog"), true), BACK_PRIORITY.modal);
    try {
      expect([dispatchBack(), closed.slice()]).toEqual([true, ["lightbox"]]);
      expect([dispatchBack(), closed.slice()]).toEqual([true, ["lightbox", "dialog"]]);
    } finally {
      offDlg();
      offLb();
    }
  });

  it("App 启动 startConnection 同步抛错进入 reportError；State 清理准确裁剪已删/已归档会话状态", async () => {
    patchQuestionDraft("hub-1", "s1", "q1", { singleDraft: "draft-s1" });
    patchQuestionDraft("hub-1", "s2", "q2", { singleDraft: "draft-s2" });
    patchQuestionDraft("hub-2", "s1", "q1", { singleDraft: "draft-h2-s1" });
    clearQuestionDraftsForSession("hub-1", "s1");
    expect(getQuestionDraft("hub-1", "s1", "q1").singleDraft).toBe("");
    expect(getQuestionDraft("hub-1", "s2", "q2").singleDraft).toBe("draft-s2");
    expect(getQuestionDraft("hub-2", "s1", "q1").singleDraft).toBe("draft-h2-s1");

    addPendingSend({ key: "k1", sessionId: "s1", text: "hi", images: [], ts: 1, mode: "send" });
    addPendingSend({ key: "k2", sessionId: "s2", text: "yo", images: [], ts: 2, mode: "send" });
    clearPendingSendsForSession("s1");
    expect(hasPendingSends("s1")).toBe(false);
    expect(hasPendingSends("s2")).toBe(true);

    const [keep, drop] = [mkSession("keep-s", 20), mkSession("drop-s", 10)];
    useMesh.setState({ sessions: [keep, drop] });
    setQueueHeld("keep-s", true, 5);
    setQueueHeld("drop-s", true, 8);
    patchQuestionDraft("hub-1", "drop-s", "q1", { singleDraft: "stale" });
    addPendingSend({
      key: "pk1",
      sessionId: "drop-s",
      text: "pending",
      images: [],
      ts: 3,
      mode: "send",
    });
    runRestoreSessionList(useMesh, loadingBuffers, [keep]);
    expect([
      isQueueHeld("keep-s"),
      getQueueSeq("keep-s"),
      isQueueHeld("drop-s"),
      getQueueSeq("drop-s"),
      getQuestionDraft("hub-1", "drop-s", "q1").singleDraft,
      hasPendingSends("drop-s"),
    ]).toEqual([true, 5, false, 0, "", false]);

    const sArch = mkSession("s-arch", 10, false);
    useMesh.setState({ sessions: [sArch], queues: { "s-arch": [] } });
    setQueueHeld("s-arch", true, 12);
    const archEv = {
      seq: 13,
      ts: 20,
      session_id: "s-arch",
      event: {
        type: "session_updated" as const,
        session: { ...sArch, updated_at: 20, archived: true },
      },
    };
    runIngest(
      useMesh,
      loadingBuffers,
      () => false,
      () => undefined,
      [archEv],
    );
    expect([isQueueHeld("s-arch"), getQueueSeq("s-arch")]).toEqual([false, 0]);

    vi.resetModules();
    const reportErr = vi.fn();
    const mocks: Array<[string, () => Record<string, unknown>]> = [
      ["../src/bridge", () => ({ loadBridge: () => Promise.resolve({}) })],
      [
        "../src/state/connection",
        () => ({
          startConnection: () => {
            throw new Error("sync boom");
          },
        }),
      ],
      ["../src/state/errors", () => ({ reportError: reportErr })],
      ["../src/state/prefs", () => ({ useApplyPrefs: () => {} })],
      ["../src/views/AppShell", () => ({ AppShell: () => <div>shell</div> })],
    ];
    mocks.forEach(([m, factory]) => vi.doMock(m, factory));
    try {
      const { App } = await import("../src/App");
      render(<App />);
      await waitFor(() =>
        expect(reportErr).toHaveBeenCalledWith(expect.objectContaining({ message: "sync boom" })),
      );
    } finally {
      mocks.forEach(([m]) => vi.doUnmock(m));
    }
  });
});
