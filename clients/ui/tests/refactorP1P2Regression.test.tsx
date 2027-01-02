// 前端重构组③ P1/P2 Bug 修复与核心性能优化回归测试套件（确定性、零固定 sleep）。

import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { createRef, useState, type ChangeEvent } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ErrorBoundary } from "../src/components/ErrorBoundary";
import { Lightbox } from "../src/components/Lightbox";
import { fixMermaidContrast } from "../src/components/mermaidContrast";
import { Select } from "../src/components/Select";
import { ensureSyntaxLanguage, isSyntaxLanguageReady } from "../src/components/syntax";
import { useVirtualWindow } from "../src/components/useVirtualWindow";
import { alertBatch } from "../src/state/alertBatch";
import { getFileScroll, saveFileScroll, useCodeReader } from "../src/state/codeReader";
import { startConnection } from "../src/state/connection";
import { createEventBatcher } from "../src/state/connectionBatch";
import { markParentsCollabDirty } from "../src/state/ingest";
import {
  addPendingSend,
  clearAllPendingSends,
  consumePendingSend,
  hasPendingSends,
} from "../src/state/pendingSends";
import {
  patchQuestionDraft,
  resetQuestionDraftsForTest,
  useQuestionDraft,
} from "../src/state/questionDrafts";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE } from "../src/state/timeline";
import { clearComposerInsert, insertToComposer, resetComposerInserts } from "../src/state/ui";
import * as collabRefresh from "../src/state/collabRefresh";
import { initUpdater, onUpdateEvent, stopUpdater, useUpdater } from "../src/state/updater";
import * as workspace from "../src/state/workspace";
import { useSingleImagePicker } from "../src/views/composer/composerImages";
import { SettingsView } from "../src/views/settings/SettingsView";
import { useGitBranchDiff } from "../src/views/workspace/useGitBranchDiff";
import { createTestBridge, testConnectedState, testHub } from "./fixtures/bridge";
import { resetMeshState, testEnvelope, testSession, testTurnFinished } from "./fixtures/domain";

afterEach(() => {
  cleanup();
  clearAllPendingSends();
  resetComposerInserts();
  resetQuestionDraftsForTest();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("P1 Bug 修复回归", () => {
  it("Bug #1: 单条 bg_tasks_changed 绕过批处理时仍标脏父会话 collabDirty 并触发协作刷新", async () => {
    const parent = testSession({ id: "parent-1", status: "idle" });
    const child = testSession({ id: "child-1", parent_id: "parent-1", status: "running" });
    const refreshSpy = vi.spyOn(collabRefresh, "refreshCollabIfDirty").mockResolvedValue(undefined);
    const { bridge, emit } = createTestBridge({
      listHubs: async () => [testHub("h1", "H1")],
      getHubState: async () => testConnectedState("h1", "H1"),
      invoke: async (_hubId, cmd) => {
        if (cmd.type === "list_sessions") return { type: "sessions", sessions: [parent, child] };
        return { type: "ok" };
      },
    });
    resetMeshState({
      hubId: "h1",
      hubs: [testHub("h1", "H1")],
      connection: testConnectedState("h1", "H1"),
      sessions: [parent, child],
      activeId: "parent-1",
      timelines: {
        "parent-1": { ...EMPTY_TIMELINE, loaded: true, lastSeq: 1, firstSeq: 1 },
      },
    });

    const stop = startConnection(bridge);
    try {
      await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
      useMesh.setState({
        sessions: [parent, child],
        activeId: "parent-1",
        timelines: {
          "parent-1": { ...EMPTY_TIMELINE, loaded: true, lastSeq: 1, firstSeq: 1 },
        },
      });
      emit({
        kind: "envelope",
        hubId: "h1",
        envelope: testEnvelope(0, "child-1", { type: "bg_tasks_changed" }),
      });
      await waitFor(() => expect(refreshSpy).toHaveBeenCalledWith("parent-1", expect.any(Number)));
      expect(useMesh.getState().collabDirty["parent-1"]).toBe(true);
    } finally {
      stop();
    }

    resetMeshState({
      activeId: "parent-1",
      sessions: [parent, child],
      timelines: {
        "parent-1": { ...EMPTY_TIMELINE, loaded: true, lastSeq: 1, firstSeq: 1 },
      },
    });
    expect(markParentsCollabDirty(useMesh, new Set(["child-1"]))).toEqual(["parent-1"]);
    expect(useMesh.getState().collabDirty["parent-1"]).toBe(true);
  });

  it("Bug #2 + Perf #5: ErrorBoundary resetKey 健康态保活不重挂、出错后切 resetKey 自动恢复；窄屏设置返回清空 settingsPage", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    let mounts = 0;
    function Counter(props: { boom?: boolean }) {
      const [n, setN] = useState(() => {
        mounts += 1;
        return 0;
      });
      if (props.boom) throw new Error("boom");
      return (
        <button type="button" onClick={() => setN((v) => v + 1)}>
          count:{n}
        </button>
      );
    }

    const view = render(
      <ErrorBoundary resetKey="s1">
        <Counter />
      </ErrorBoundary>,
    );
    fireEvent.click(screen.getByRole("button", { name: "count:0" }));
    expect(screen.getByRole("button", { name: "count:1" })).toBeTruthy();

    view.rerender(
      <ErrorBoundary resetKey="s2">
        <Counter />
      </ErrorBoundary>,
    );
    expect(mounts).toBe(1);
    expect(screen.getByRole("button", { name: "count:1" })).toBeTruthy();

    view.rerender(
      <ErrorBoundary resetKey="s2">
        <Counter boom />
      </ErrorBoundary>,
    );
    expect(screen.getByText("当前页面遇到异常")).toBeTruthy();
    view.rerender(
      <ErrorBoundary resetKey="s3">
        <Counter />
      </ErrorBoundary>,
    );
    expect(screen.getByRole("button", { name: "count:0" })).toBeTruthy();
    errSpy.mockRestore();
    view.unmount();

    resetMeshState({
      mode: "settings",
      settingsPage: "general",
      hubId: "h1",
      hubs: [testHub("h1", "H1")],
    });
    const settingsView = render(<SettingsView narrow />);
    fireEvent.click(screen.getByTitle("返回"));
    expect(useMesh.getState().settingsPage).toBeNull();
    settingsView.unmount();
  });

  it("Bug #3: useSingleImagePicker 超时解锁 UI 后保留 originRef，跨会话回传文件仍被防串台拦截", () => {
    vi.useFakeTimers();
    const onFile = vi.fn();
    const inputRef = createRef<HTMLInputElement>();
    const input = document.createElement("input");
    input.type = "file";
    vi.spyOn(input, "click").mockImplementation(() => undefined);
    inputRef.current = input;

    const { result, rerender } = renderHook(
      ({ sid }: { sid: string }) =>
        useSingleImagePicker(inputRef, onFile, { sid, hubId: "h1", archived: false }),
      { initialProps: { sid: "s1" } },
    );

    act(() => {
      result.current.openPicker();
    });
    expect(result.current.picking).toBe(true);

    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(result.current.picking).toBe(false);

    rerender({ sid: "s2" });
    const file = new File(["abc"], "late.png", { type: "image/png" });
    act(() => {
      result.current.onInputChange({
        target: { files: [file] as unknown as FileList, value: "late.png" },
      } as unknown as ChangeEvent<HTMLInputElement>);
    });
    expect(onFile).not.toHaveBeenCalled();
  });

  it("Bug #5: 前端热更新进入 error 态保留 updateKind: 'ui'，避免重试误走 Hub 强制重启", async () => {
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({
        status: "available",
        current: "0.7.0",
        version: "0.7.1",
        notes: "",
        updateKind: "ui",
      }),
    });
    await initUpdater(bridge);
    try {
      expect(useUpdater.getState().state.status).toBe("available");
      act(() => {
        onUpdateEvent({ status: "error", current: "0.7.0", message: "network glitch" });
      });
      const st = useUpdater.getState().state;
      expect(st.status).toBe("error");
      if (st.status === "error") {
        expect(st.updateKind).toBe("ui");
        expect(st.version).toBe("0.7.1");
      }
    } finally {
      stopUpdater(bridge);
    }
  });

  it("Bug #7: useGitBranchDiff 在刷新 graphTick 或断连时同步关闭当前分支 Diff", async () => {
    vi.spyOn(workspace, "loadGitBranchDiff").mockImplementation(async (_sid, opts) => ({
      base_ref: "main",
      current_branch: "feat/a",
      merge_base: "abc1234",
      commit_count: 1,
      files: [{ path: "a.ts", status: "M", additions: 1, deletions: 0 }],
      diff: opts?.includeDiff ? "@@ -1 +1 @@\n-a\n+b\n" : "",
      truncated: false,
    }));
    resetMeshState({
      hubId: "h1",
      hubs: [testHub("h1", "H1")],
      connection: testConnectedState("h1", "H1"),
    });

    const { result, rerender } = renderHook(
      ({ graphTick }: { graphTick: number }) =>
        useGitBranchDiff({
          sessionId: "s1",
          active: true,
          graphTick,
          currentBranch: "feat/a",
          branches: [
            { name: "main", current: false, remote: false, ahead: 0, behind: 0 },
            { name: "feat/a", current: true, remote: false, ahead: 1, behind: 0 },
          ],
          onClearOtherDiffs: () => undefined,
        }),
      { initialProps: { graphTick: 1 } },
    );
    await waitFor(() => expect(result.current.summary?.files).toHaveLength(1));
    act(() => {
      result.current.openDiff("a.ts");
    });
    await waitFor(() => expect(result.current.activeDiff?.path).toBe("a.ts"));

    rerender({ graphTick: 2 });
    await waitFor(() => expect(result.current.activeDiff).toBeNull());

    act(() => {
      result.current.openDiff("a.ts");
    });
    await waitFor(() => expect(result.current.activeDiff?.path).toBe("a.ts"));
    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    await waitFor(() => expect(result.current.activeDiff).toBeNull());
  });

  it("Bug #9 + Perf #10a: fixMermaidContrast 对暗底显式 rgb(0, 0, 0) 文本触发对比度救援", () => {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    const g = document.createElementNS("http://www.w3.org/2000/svg", "g");
    const rect = document.createElementNS("http://www.w3.org/2000/svg", "rect");
    rect.setAttribute("fill", "#111827");
    const text = document.createElementNS("http://www.w3.org/2000/svg", "text");
    text.textContent = "暗底黑字";
    text.style.fill = "rgb(0, 0, 0)";
    g.append(rect, text);
    svg.append(g);
    document.body.appendChild(svg);
    try {
      fixMermaidContrast(svg, true);
      expect(text.style.fill).not.toBe("rgb(0, 0, 0)");
      expect(text.style.fill).not.toBe("");
    } finally {
      svg.remove();
    }
  });

  it("Bug #10: Select 清理临时 tabindex='-1'；Lightbox 双击稳定 1x -> 2x -> 1x", () => {
    const { container, unmount } = render(
      <div className="host-box">
        <Select
          value="a"
          groups={[
            {
              options: [
                { value: "a", label: "A" },
                { value: "b", label: "B" },
              ],
            },
          ]}
          onChange={() => undefined}
        />
      </div>,
    );
    const host = container.querySelector(".host-box") as HTMLElement;
    const btn = screen.getByRole("combobox");
    fireEvent.click(btn);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(host.getAttribute("tabindex")).toBeNull();
    unmount();

    const lb = render(<Lightbox src="data:image/png;base64,AA==" onClose={() => undefined} />);
    const img = document.querySelector("img") as HTMLImageElement;
    fireEvent.click(img);
    fireEvent.click(img);
    fireEvent.doubleClick(img);
    expect(img.dataset.zoom).toBe("2");
    vi.spyOn(Date, "now").mockReturnValue(Date.now() + 1000);
    fireEvent.doubleClick(img);
    expect(img.dataset.zoom).toBe("1");
    lb.unmount();
  });
});

describe("P2 边界 Bug 与核心性能不变量回归", () => {
  it("Bug #11a/b/c/e: clearComposerInsert 按 activeId 出队、pendingSend 容忍时钟偏移、questionDrafts 纯读、alertBatch 按 seq 排序", () => {
    resetMeshState({ activeId: "s1" });
    insertToComposer("s1", "a");
    insertToComposer("s2", "other");
    const first = useMesh.getState().composerInsert;
    clearComposerInsert(first!.tick);
    expect(useMesh.getState().composerInsert).toBeNull();

    addPendingSend({
      key: "p1",
      sessionId: "s1",
      text: "hello",
      images: [],
      ts: 100_000,
      mode: "send",
    });
    consumePendingSend("s1", "hello", 0, undefined, undefined, 96_000);
    expect(hasPendingSends("s1")).toBe(false);
    addPendingSend({
      key: "p2",
      sessionId: "s1",
      text: "hello",
      images: [],
      ts: 100_000,
      mode: "send",
    });
    consumePendingSend("s1", "hello", 0, undefined, undefined, 90_000);
    expect(hasPendingSends("s1")).toBe(true);

    const setItemSpy = vi.spyOn(Storage.prototype, "setItem");
    patchQuestionDraft("h1", "s1", "q1", { singleDraft: "draft-val" });
    setItemSpy.mockClear();
    const { result, unmount } = renderHook(() => useQuestionDraft("h1", "s1", "q1"));
    expect(result.current[0].singleDraft).toBe("draft-val");
    expect(setItemSpy).not.toHaveBeenCalled();
    unmount();

    // alertBatch 批内乱序正 seq 先按 seq 排序，确保 approval_resolved(seq=2) 覆盖 approval_requested(seq=1)
    alertBatch.reset();
    const out = alertBatch.processBatch(
      "h1",
      [
        testEnvelope(2, "s1", {
          type: "approval_resolved",
          approval_id: "ap1",
          decision: "allow",
        }),
        testEnvelope(1, "s1", {
          type: "approval_requested",
          request: {
            id: "ap1",
            session_id: "s1",
            tool_name: "bash",
            summary: "ls",
            detail: null,
            created_at: 100,
          },
        }),
      ],
      [
        {
          kind: "approval",
          title: "s1",
          error: null,
          away: true,
          target: { hubId: "h1", sessionId: "s1", kind: "approval", requestId: "ap1" },
        },
      ],
    );
    expect(out).toEqual([]);
  });

  it("Perf #1/#2/#3/#6: connectionBatch 合并纯 delta 延迟刷出、codeReader 非响应式滚动记忆、useVirtualWindow 屏外空窗、冷门语言按需加载", async () => {
    vi.useFakeTimers();
    resetMeshState({
      hubId: "h1",
      activeId: "s1",
      sessions: [testSession({ id: "s1", status: "running" })],
      timelines: {
        s1: { ...EMPTY_TIMELINE, loaded: true, lastSeq: 0 },
      },
    });
    const batcher = createEventBatcher({ schedule: vi.fn(), cancel: vi.fn() });
    batcher.enqueue(
      "h1",
      testEnvelope(1, "s1", { type: "turn_started", turn_id: "t1", kind: "chat" }),
    );
    batcher.drain("flush");
    batcher.enqueueBatch("h1", [testEnvelope(2, "s1", { type: "text_delta", text: "hello" })]);
    batcher.enqueueBatch("h1", [testEnvelope(3, "s1", { type: "text_delta", text: " world" })]);
    expect(useMesh.getState().timelines.s1?.lastSeq).toBe(1);
    vi.advanceTimersByTime(20);
    expect(useMesh.getState().timelines.s1?.lastSeq).toBe(3);

    batcher.enqueueBatch("h1", [testEnvelope(4, "s1", testTurnFinished("t1", true))]);
    expect(useMesh.getState().timelines.s1?.lastSeq).toBe(4);
    batcher.drain("discard");
    vi.useRealTimers();

    const beforeState = useCodeReader.getState();
    saveFileScroll("h1:s1", "src/app.ts", 240);
    expect(useCodeReader.getState()).toBe(beforeState);
    expect(getFileScroll("h1:s1", "src/app.ts")).toBe(240);

    const scroller = document.createElement("div");
    const anchor = document.createElement("div");
    scroller.appendChild(anchor);
    document.body.appendChild(scroller);
    Object.defineProperty(scroller, "clientHeight", { value: 400, configurable: true });
    vi.spyOn(scroller, "getBoundingClientRect").mockReturnValue({
      top: 0,
      bottom: 400,
      left: 0,
      right: 300,
      width: 300,
      height: 400,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    vi.spyOn(anchor, "getBoundingClientRect").mockReturnValue({
      top: 5000,
      bottom: 10000,
      left: 0,
      right: 300,
      width: 300,
      height: 5000,
      x: 0,
      y: 5000,
      toJSON: () => ({}),
    });
    const anchorRef = { current: anchor };
    const { result: vw } = renderHook(() =>
      useVirtualWindow({
        count: 100,
        rowHeight: 32,
        threshold: 20,
        overscan: 5,
        resolveScroller: () => scroller,
        anchorRef,
      }),
    );
    expect(vw.current.end).toBeLessThan(vw.current.start);
    expect(vw.current.topPx).toBe(3200);
    scroller.remove();

    expect(isSyntaxLanguageReady("typescript")).toBe(true);
    expect(isSyntaxLanguageReady("haskell")).toBe(false);
    expect(await ensureSyntaxLanguage("haskell")).toBe(true);
    expect(isSyntaxLanguageReady("haskell")).toBe(true);
  });
});
