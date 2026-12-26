// v0.8.53 跨模块协同收尾回归测试（State 清理接线、异常安全、额度钳位、返回栈优先级、关闭禁用、守卫失效、BiDi 净化与单一真源）。

import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Dialog } from "../src/components/overlays";
import { QuotaBuckets } from "../src/components/QuotaBuckets";
import { formatFileMention, normalizeQuotaPercent, safeBidiText } from "../src/lib/format";
import { BACK_PRIORITY, dispatchBack, registerBackHandler } from "../src/state/back";
import { errorLine, errorText, reportError, toError } from "../src/state/errors";
import * as hubActions from "../src/state/hubActions";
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
import {
  addReviewAnnotation,
  clearReviewAnnotationsForHub,
  listReviewAnnotations,
} from "../src/state/reviewAnnotations";
import { loadingBuffers, useMesh } from "../src/state/store";
import { TopBar } from "../src/views/chat/TopBar";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { useHubSlotGuard, useModalBack, useNow } from "../src/views/hooks";
import { summarizeQuotaStrip } from "../src/views/sidebar/QuotaStrip";
import { makeSession } from "../src/bridge/mockData";
import { deferred } from "./fixtures/domain";

beforeEach(() => {
  vi.useRealTimers();
  clearAllPendingSends();
  clearQueueHeld();
  resetQuestionDraftsForTest();
  clearReviewAnnotationsForHub("hub-1");
  clearReviewAnnotationsForHub("hub-2");
  loadingBuffers.clear();
  useMesh.setState({
    hubId: "hub-1",
    connection: {
      state: "connected",
      latestSeq: 10,
      latencyMs: 5,
      via: "lan",
      server: {
        name: "Test Hub",
        version: "0.8.53",
        node_id: "node-1",
        platform: "macos",
        data_dir: "/tmp",
        log_path: "/tmp/hub.log",
      },
      link: null,
    },
    sessions: [],
    timelines: {},
    queues: {},
    toasts: [],
    activeId: null,
    newChat: null,
    drafts: {},
    panels: {},
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.useRealTimers();
  clearAllPendingSends();
  clearQueueHeld();
  resetQuestionDraftsForTest();
  clearReviewAnnotationsForHub("hub-1");
  clearReviewAnnotationsForHub("hub-2");
});

describe("State 跨模块持久化与清理接线 (V50-163 / V50-164 / V50-431 / V50-1042)", () => {
  it("clearQuestionDraftsForSession 与 clearPendingSendsForSession 仅清理目标会话", () => {
    patchQuestionDraft("hub-1", "s1", "q1", { singleDraft: "draft-s1" });
    patchQuestionDraft("hub-1", "s2", "q2", { singleDraft: "draft-s2" });
    patchQuestionDraft("hub-2", "s1", "q1", { singleDraft: "draft-h2-s1" });
    clearQuestionDraftsForSession("hub-1", "s1");
    expect(getQuestionDraft("hub-1", "s1", "q1").singleDraft).toBe("");
    expect(getQuestionDraft("hub-1", "s2", "q2").singleDraft).toBe("draft-s2");
    expect(getQuestionDraft("hub-2", "s1", "q1").singleDraft).toBe("draft-h2-s1");

    addPendingSend({ key: "k1", sessionId: "s1", text: "hi", images: [], ts: 1 });
    addPendingSend({ key: "k2", sessionId: "s2", text: "yo", images: [], ts: 2 });
    clearPendingSendsForSession("s1");
    expect(hasPendingSends("s1")).toBe(false);
    expect(hasPendingSends("s2")).toBe(true);
  });

  it("runRestoreSessionList 裁剪已删除会话的 queueMeta / reviewAnnotations / questionDrafts / pendingSends", () => {
    const keep = makeSession({
      id: "keep-s",
      title: "keep",
      provider: "codex",
      model: "m1",
      updated_at: 20,
    });
    const drop = makeSession({
      id: "drop-s",
      title: "drop",
      provider: "codex",
      model: "m1",
      updated_at: 10,
    });
    useMesh.setState({ sessions: [keep, drop] });
    setQueueHeld("keep-s", true, 5);
    setQueueHeld("drop-s", true, 8);
    addReviewAnnotation({
      sessionId: "keep-s",
      hubId: "hub-1",
      path: "a.ts",
      startLine: 1,
      endLine: 1,
      note: "keep note",
    });
    addReviewAnnotation({
      sessionId: "drop-s",
      hubId: "hub-1",
      path: "b.ts",
      startLine: 1,
      endLine: 1,
      note: "drop note",
    });
    patchQuestionDraft("hub-1", "drop-s", "q1", { singleDraft: "stale" });
    addPendingSend({ key: "pk1", sessionId: "drop-s", text: "pending", images: [], ts: 3 });

    runRestoreSessionList(useMesh, loadingBuffers, [keep]);

    expect(isQueueHeld("keep-s")).toBe(true);
    expect(getQueueSeq("keep-s")).toBe(5);
    expect(isQueueHeld("drop-s")).toBe(false);
    expect(getQueueSeq("drop-s")).toBe(0);
    expect(listReviewAnnotations("keep-s", "hub-1")).toHaveLength(1);
    expect(listReviewAnnotations("drop-s", "hub-1")).toHaveLength(0);
    expect(getQuestionDraft("hub-1", "drop-s", "q1").singleDraft).toBe("");
    expect(hasPendingSends("drop-s")).toBe(false);
  });

  it("runIngest 归档会话时一并清理 queueSeqBySession 水位与 held 态 (V50-164)", () => {
    const s1 = makeSession({
      id: "s-arch",
      title: "arch",
      provider: "codex",
      model: "m1",
      updated_at: 10,
      archived: false,
    });
    useMesh.setState({ sessions: [s1], queues: { "s-arch": [] } });
    setQueueHeld("s-arch", true, 12);
    expect(getQueueSeq("s-arch")).toBe(12);
    expect(isQueueHeld("s-arch")).toBe(true);

    runIngest(
      useMesh,
      loadingBuffers,
      () => false,
      () => undefined,
      [
        {
          seq: 13,
          ts: 20,
          session_id: "s-arch",
          event: {
            type: "session_updated",
            session: { ...s1, updated_at: 20, archived: true },
          },
        },
      ],
    );

    expect(isQueueHeld("s-arch")).toBe(false);
    expect(getQueueSeq("s-arch")).toBe(0);
  });
});

describe("异常对象安全格式化、长错误截断与未知 localHost 错误码 (V50-248 / V50-696)", () => {
  it("遇到抛错 getter 不崩断错误处理链", () => {
    const evil = {};
    Object.defineProperty(evil, "message", {
      get() {
        throw new Error("getter boom");
      },
    });
    Object.defineProperty(evil, "code", {
      get() {
        throw new Error("code boom");
      },
    });
    Object.defineProperty(evil, "detail", {
      get() {
        throw new Error("detail boom");
      },
    });
    Object.defineProperty(evil, "localHost", {
      get() {
        throw new Error("localHost boom");
      },
    });

    expect(() => toError(evil)).not.toThrow();
    expect(() => errorText(evil)).not.toThrow();
    expect(() => errorLine(evil)).not.toThrow();
    expect(() => reportError(evil)).not.toThrow();
  });

  it("未知错误码但 localHost: true 时保留 message 且不被 SILENT 吞掉", () => {
    const localErr = {
      localHost: true,
      code: "future_local_code",
      detail: "permission denied",
      message: "本地权限被拒绝",
    };
    expect(errorText(localErr)).toBe("本地权限被拒绝");
    reportError(localErr);
    expect(useMesh.getState().toasts.at(-1)?.text).toBe("本地权限被拒绝");
  });

  it("超长错误详情安全截断且不劈裂代理对", () => {
    const huge = "a".repeat(1999) + "😀" + "b".repeat(500);
    const parsed = toError(new Error(huge));
    expect(parsed.detail.endsWith("…")).toBe(true);
    expect(parsed.detail.length).toBeLessThanOrEqual(2001);
    expect(parsed.detail.includes("\uFFFD")).toBe(false);
  });
});

describe("额度百分比有限性与 [0, 100] 钳位 (V50-514)", () => {
  it("normalizeQuotaPercent 与 QuotaBuckets / summarizeQuotaStrip 阻断 NaN、负值与 >100%", () => {
    expect(normalizeQuotaPercent(Number.NaN)).toBeNull();
    expect(normalizeQuotaPercent(Number.POSITIVE_INFINITY)).toBeNull();
    expect(normalizeQuotaPercent(-15)).toBe(0);
    expect(normalizeQuotaPercent(140)).toBe(100);
    expect(normalizeQuotaPercent(42)).toBe(42);

    const view = render(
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
    expect(view.container.textContent).not.toContain("NaN%");
    expect(view.container.textContent).not.toContain("-15%");
    expect(view.container.textContent).not.toContain("140%");
    expect(view.container.textContent).toContain("暂不适用");
    expect(view.container.textContent).toContain("剩余 0%");
    expect(view.container.textContent).toContain("剩余 100%");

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
  });
});

describe("返回栈优先级、AddHubDialog closeDisabled、守卫失效与 BiDi 净化", () => {
  it("V50-562: Lightbox 返回优先级高于 Dialog，即使 Dialog 后注册也先关 Lightbox", () => {
    expect(BACK_PRIORITY.lightbox).toBeGreaterThan(BACK_PRIORITY.modal);
    const closed: string[] = [];
    let offLightbox: (() => void) | null = null;
    offLightbox = registerBackHandler(() => {
      closed.push("lightbox");
      offLightbox?.();
      return true;
    }, BACK_PRIORITY.lightbox);
    const offDialog = registerBackHandler(() => {
      closed.push("dialog");
      return true;
    }, BACK_PRIORITY.modal);

    try {
      expect(dispatchBack()).toBe(true);
      expect(closed).toEqual(["lightbox"]);
      expect(dispatchBack()).toBe(true);
      expect(closed).toEqual(["lightbox", "dialog"]);
    } finally {
      offDialog();
      offLightbox();
    }
  });

  it("V50-1012/413/678: AddHubDialog 提交中右上角关闭真实取消并关窗（不锁死模态框）", async () => {
    const gate = deferred<boolean>();
    vi.spyOn(hubActions, "addHub").mockImplementation(() => gate.promise);
    useMesh.setState({ dialog: { kind: "addHub" } });
    render(<AddHubDialog />);
    fireEvent.change(screen.getByPlaceholderText("输入 ma1-… 配对码"), {
      target: { value: "ma1-test" },
    });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    const closeBtn = screen.getByRole("button", { name: "关闭" }) as HTMLButtonElement;
    expect(closeBtn.disabled).toBe(false);
    fireEvent.click(closeBtn);
    expect(useMesh.getState().dialog).toBeNull();
    await act(async () => {
      gate.resolve(false);
      await Promise.resolve();
    });
  });

  it("useModalBack 支持自定义优先级且 Dialog closeDisabled 生效", () => {
    const onClose = vi.fn();
    renderHook(() => useModalBack(onClose, true, BACK_PRIORITY.lightbox));
    const offLower = registerBackHandler(() => true, BACK_PRIORITY.modal);
    try {
      expect(dispatchBack()).toBe(true);
      expect(onClose).toHaveBeenCalledTimes(1);
    } finally {
      offLower();
    }

    const dlgClose = vi.fn();
    render(
      <Dialog title="锁定弹窗" closeDisabled onClose={dlgClose}>
        <span>body</span>
      </Dialog>,
    );
    expect((screen.getByRole("button", { name: "关闭" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("V50-820: useHubSlotGuard 在 prop hubId 变更时立即作废旧 isCurrent()", () => {
    const { result, rerender } = renderHook(({ id }) => useHubSlotGuard(id), {
      initialProps: { id: "hub-1" },
    });
    const isAlive = result.current.begin("load");
    expect(isAlive()).toBe(true);
    rerender({ id: "hub-2" });
    expect(isAlive()).toBe(false);
  });

  it("V50-855: useNow 从周期切换为 null 时刷新至最新时刻而非停留旧快照", () => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
    const { result, rerender } = renderHook(({ ms }: { ms: number | null }) => useNow(ms), {
      initialProps: { ms: 1000 as number | null },
    });
    expect(result.current).toBe(1_000_000);
    vi.setSystemTime(1_005_000);
    rerender({ ms: null });
    expect(result.current).toBe(1_005_000);
  });

  it("V50-433 / V50-720 / V50-903: formatFileMention、TopBar BiDi 隔离与 PANEL_WIDTH_MAX 单一真源", () => {
    expect(formatFileMention("dir/a\u202e\nb.ts", 3, 5)).toBe("@dir/a b.ts:L3-L5");
    expect(safeBidiText("report_\u202efdp.exe")).toBe("report_[U+202E]fdp.exe");
    expect(PANEL_WIDTH_MAX).toBe(1600);

    const session = makeSession({
      id: "s-bidi",
      title: "report_\u202efdp.exe",
      provider: "codex",
      model: "m1",
      cwd: "/tmp/dir_\u202eevil",
    });
    useMesh.setState({ sessions: [session], activeId: session.id });
    const view = render(
      <TopBar session={session} narrow={false} collapsed={false} onExpand={() => undefined} />,
    );
    expect(view.container.textContent).toContain("[U+202E]");
    expect(view.container.textContent).not.toContain("\u202e");
  });
});
