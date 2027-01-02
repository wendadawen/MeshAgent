// TasksTab 日志轮询、VirtualCodeLines 首帧窗口、断线恢复、SVG 净化与全屏菜单 Escape 层级回归测试。

import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import type { FileContent } from "../src/protocol";
import { useMesh } from "../src/state/store";
import type { BgTaskInfo, Session } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import { FilePreviewPane } from "../src/views/workspace/filePreview";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { GitTab } from "../src/views/workspace/GitTab";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { computeLineWindow, VirtualCodeLines } from "../src/views/workspace/VirtualCodeLines";
import { testConnectedState, testServerInfo } from "./fixtures/bridge";
import {
  deferred,
  flushMicrotasks as flushRawMicrotasks,
  resetMeshState,
  testTask,
} from "./fixtures/domain";

describe("TasksTab 运行中任务日志轮询与清理", () => {
  const CONNECTED_STATE = testConnectedState("hub-poll", "测试 Hub", {
    server: testServerInfo("hub-poll", "测试 Hub", { version: "0.7.4" }),
    latencyMs: 5,
  });
  const makeTask = (partial: Partial<BgTaskInfo> & { id: string; name: string }) =>
    testTask({ pid: 2048, ...partial });
  const makeLog = (task_id: string, log: string) => ({ task_id, log, truncated: false });
  const flushMicrotasks = async () => {
    await act(() => flushRawMicrotasks(2));
  };

  let session: Session;

  beforeEach(() => {
    vi.useFakeTimers();
    session = makeSession({
      id: "sess-poll",
      title: "日志轮询会话",
      provider: "codex",
      model: "gpt-5",
    });
    resetMeshState({
      hubId: "hub-poll",
      connection: CONNECTED_STATE,
      sessions: [session],
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("首次日志未返回时列表刷新，等上一次读完再补读", async () => {
    const first = deferred<ReturnType<typeof makeLog>>();
    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([makeTask({ id: "a", name: "任务" })]);
    const read = vi
      .spyOn(workspace, "readBgTaskLog")
      .mockReturnValueOnce(first.promise)
      .mockResolvedValue(makeLog("a", "最新输出"));
    const view = render(<TasksTab session={session} />);
    await flushMicrotasks();
    fireEvent.click(view.getByText("任务"));
    act(() =>
      emitWorkspaceEvent({
        seq: 1,
        ts: Date.now(),
        session_id: session.id,
        event: { type: "bg_tasks_changed" },
      }),
    );
    await flushMicrotasks();
    expect(read).toHaveBeenCalledOnce();
    first.resolve(makeLog("a", "旧输出"));
    await flushMicrotasks();
    expect(read).toHaveBeenCalledTimes(2);
    expect(view.getByText("最新输出")).toBeTruthy();
  });

  it("进程进入任务页预读一次但不轮询，展开期间每 5 秒更新一次，读取失败写在列表位置，收起后停止", async () => {
    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([]);
    const tree = vi
      .spyOn(workspace, "listSessionProcessTree")
      .mockResolvedValueOnce([])
      .mockResolvedValueOnce([])
      .mockRejectedValueOnce({ code: "io_error", detail: "ps 失败" })
      .mockResolvedValue([]);
    const view = render(<TasksTab session={session} />);
    await flushMicrotasks();
    expect(tree).toHaveBeenCalledTimes(1);

    await act(() => vi.advanceTimersByTimeAsync(15_000));
    expect(tree).toHaveBeenCalledTimes(1);

    fireEvent.click(view.getByRole("button", { name: "进程" }));
    await flushMicrotasks();
    expect(tree).toHaveBeenCalledTimes(2);

    await act(() => vi.advanceTimersByTimeAsync(5000));
    expect(tree).toHaveBeenCalledTimes(3);
    expect(view.getByRole("alert").textContent).toContain("ps 失败");
    expect(useMesh.getState().toasts).toHaveLength(0);

    await act(() => vi.advanceTimersByTimeAsync(5000));
    expect(view.queryByRole("alert")).toBeNull();
    expect(tree).toHaveBeenCalledTimes(4);

    fireEvent.click(view.getByRole("button", { name: "进程" }));
    await act(() => vi.advanceTimersByTimeAsync(15_000));
    expect(tree).toHaveBeenCalledTimes(4);
  });

  it("展开运行中任务日志后按周期拉取最新输出，任务结束后自动停止轮询", async () => {
    let tasks: BgTaskInfo[] = [makeTask({ id: "t-run", name: "持续构建" })];
    vi.spyOn(workspace, "listBgTasks").mockImplementation(async () => tasks);
    const readLogSpy = vi
      .spyOn(workspace, "readBgTaskLog")
      .mockResolvedValueOnce(makeLog("t-run", "step 1"))
      .mockResolvedValueOnce(makeLog("t-run", "step 1\nstep 2"))
      .mockResolvedValueOnce(makeLog("t-run", "step 1\nstep 2\nstep 3"))
      .mockResolvedValue(makeLog("t-run", "step 1\nstep 2\nstep 3\ndone"));

    const view = render(<TasksTab session={session} />);
    await flushMicrotasks();
    expect(view.getByText("持续构建")).toBeTruthy();

    fireEvent.click(view.getByText("持续构建"));
    await flushMicrotasks();
    expect(readLogSpy).toHaveBeenCalledTimes(1);
    expect(view.getByText("step 1")).toBeTruthy();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(2);
    expect(view.getByText(/step 2/)).toBeTruthy();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(3);
    expect(view.getByText(/step 3/)).toBeTruthy();

    tasks = [
      makeTask({
        id: "t-run",
        name: "持续构建",
        status: "completed",
        exit_code: 0,
        finished_at: 1_700_000_010_000,
      }),
    ];
    act(() => {
      emitWorkspaceEvent({
        seq: 2,
        ts: Date.now(),
        session_id: session.id,
        event: { type: "bg_tasks_changed" },
      });
    });
    await flushMicrotasks();
    expect(readLogSpy).toHaveBeenCalledTimes(4);
    expect(view.getByText(/done/)).toBeTruthy();
    expect(view.getByRole("img", { name: "已完成" })).toBeTruthy();

    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(4);
  });

  it("收起日志、切换到已完成任务或卸载组件时立即清理轮询，且在途请求不并发重入", async () => {
    const runningTask = makeTask({ id: "t-1", name: "运行任务", started_at: 2_000 });
    const doneTask = makeTask({
      id: "t-2",
      name: "完成任务",
      status: "completed",
      exit_code: 0,
      started_at: 1_000,
      finished_at: 1_500,
    });
    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([runningTask, doneTask]);

    const slowPoll = deferred<ReturnType<typeof makeLog>>();
    const readLogSpy = vi
      .spyOn(workspace, "readBgTaskLog")
      .mockResolvedValueOnce(makeLog("t-1", "init-1"))
      .mockResolvedValueOnce(makeLog("t-1", "init-1\npoll-1"))
      .mockResolvedValueOnce(makeLog("t-2", "done-log"))
      .mockResolvedValueOnce(makeLog("t-1", "reopen-1"))
      .mockReturnValueOnce(slowPoll.promise);

    const view = render(<TasksTab session={session} />);
    await flushMicrotasks();

    const treeBtn = view.getByRole("button", { name: /进程/ });
    const historyBtn = view.getByRole("button", { name: /已结束/ });
    expect(
      historyBtn.compareDocumentPosition(treeBtn) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(view.queryByText("完成任务")).toBeNull();
    fireEvent.click(historyBtn);

    const runRow = view.getByText("运行任务");
    const doneRow = view.getByText("完成任务");

    fireEvent.click(runRow);
    await flushMicrotasks();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(2);
    expect(view.getByText(/poll-1/)).toBeTruthy();

    fireEvent.click(runRow);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(6000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(2);

    fireEvent.click(doneRow);
    await flushMicrotasks();
    expect(readLogSpy).toHaveBeenCalledTimes(3);
    expect(view.getByText("done-log")).toBeTruthy();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(6000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(3);

    fireEvent.click(runRow);
    await flushMicrotasks();
    expect(readLogSpy).toHaveBeenCalledTimes(4);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(5);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(4000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(5);

    view.unmount();
    await act(async () => {
      slowPoll.resolve(makeLog("t-1", "late-after-unmount"));
      await Promise.resolve();
      await vi.advanceTimersByTimeAsync(6000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(5);
  });
});

describe("VirtualCodeLines、断线重连恢复与全屏菜单层级", () => {
  const CONNECTED_STATE = testConnectedState("hub-1", "测试 Hub", {
    server: testServerInfo("hub-1", "测试 Hub", {
      version: "0.7.2",
      data_dir: "/tmp",
      log_path: "/tmp/hub.log",
    }),
    latencyMs: 5,
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("computeLineWindow 在零视口或零行高下对大文件仅渲染前 200 行并估算底部占位", () => {
    const winZeroView = computeLineWindow(20_000, 0, 0, 19);
    expect(winZeroView.start).toBe(0);
    expect(winZeroView.end).toBe(199);
    expect(winZeroView.topPx).toBe(0);
    expect(winZeroView.bottomPx).toBe((20_000 - 200) * 19);

    const winZeroRow = computeLineWindow(20_000, 0, 600, 0);
    expect(winZeroRow.start).toBe(0);
    expect(winZeroRow.end).toBe(199);
    expect(winZeroRow.bottomPx).toBeGreaterThan(0);
  });

  it("万行大文件在 jsdom（clientHeight=0）首次渲染仅挂载有界窗口", () => {
    const lines = Array.from({ length: 10_000 }, (_, i) => `const n${i} = ${i};`);
    const { container } = render(
      <VirtualCodeLines
        filePath="huge.ts"
        lines={lines}
        sourceLength={lines.join("\n").length}
        lang="typescript"
        endLine={0}
        matchedLineSet={new Set()}
        activeSearchLine={null}
        searchJumpKey={0}
      />,
    );
    const renderedRows = container.querySelectorAll("[data-code-line]").length;
    expect(renderedRows).toBeGreaterThan(0);
    expect(renderedRows).toBeLessThanOrEqual(200);
  });

  it("GitTab 空单文件 Diff 显示明确提示，且 GitTab 与 FilesTab 断线重连后自动恢复加载", async () => {
    const session = makeSession({
      id: "sess-reconn",
      title: "重连测试",
      provider: "codex",
      model: "gpt-5",
    });

    useMesh.setState({
      hubId: "hub-1",
      connection: { state: "disconnected", reason: null },
      sessions: [session],
    });

    const listSpy = vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "README.md", path: "README.md", is_dir: false, size: 12 }],
    });
    const graphSpy = vi.spyOn(workspace, "loadGitGraph").mockImplementation(async () => {
      if (useMesh.getState().connection.state !== "connected") {
        throw { code: "disconnected", detail: "" };
      }
      return {
        branch: "main",
        branches: [],
        dirty_files: [],
        commits: [
          {
            sha: "abc12345",
            short_sha: "abc12345",
            message: "重命名提交",
            parents: [],
            author: "tester",
            timestamp: 1,
            refs: [],
          },
        ],
      };
    });
    vi.spyOn(workspace, "loadGitCommit").mockImplementation(async (_sid, sha, file) => ({
      sha,
      message: "重命名提交",
      author: "tester",
      timestamp: 1,
      files: file ? [] : [{ path: "missing.ts", status: "M", additions: 1, deletions: 0 }],
      diff: "",
      truncated: false,
    }));

    render(
      <>
        <FilesTab session={session} />
        <GitTab session={session} />
      </>,
    );
    expect(listSpy).not.toHaveBeenCalled();

    act(() => {
      useMesh.setState({ connection: CONNECTED_STATE });
    });
    await screen.findByText("README.md");
    const commitBtn = await screen.findByRole("button", { name: /重命名提交/ });
    expect(graphSpy).toHaveBeenCalled();

    fireEvent.click(commitBtn);
    const missingRow = await screen.findByText("missing.ts");
    fireEvent.click(missingRow);
    expect(await screen.findByText("无文本差异")).toBeTruthy();
    expect(screen.queryByText("+only-other")).toBeNull();
  });

  it("FilePreviewPane 在 SVG 无 data_base64 且未截断时经净化后以 data URL 渲染且不创建 Blob URL", async () => {
    const createUrl = vi.spyOn(URL, "createObjectURL").mockReturnValue("blob:svg-preview-1");
    const svgFile: FileContent = {
      path: "diagram.svg",
      content: '<svg xmlns="http://www.w3.org/2000/svg"><circle r="10"/></svg>',
      size: 62,
      truncated: false,
      binary: false,
      mime_type: "image/svg+xml",
      data_base64: null,
    };
    render(
      <FilePreviewPane sessionId="s1" file={svgFile} onBack={() => {}} onRefresh={() => {}} />,
    );
    const img = (await screen.findByAltText("diagram.svg")) as HTMLImageElement;
    const src = img.getAttribute("src") ?? "";
    expect(src.startsWith("data:image/svg+xml;base64,")).toBe(true);
    expect(atob(src.slice("data:image/svg+xml;base64,".length))).toContain("<circle");
    expect(createUrl).not.toHaveBeenCalled();
  });

  it("大文件按首轮实测行高定位，隐藏后可见和重复搜索也能定位", () => {
    let height = 0;
    let measure = () => {};
    vi.stubGlobal(
      "ResizeObserver",
      class {
        constructor(cb: () => void) {
          measure = cb;
        }
        observe() {}
        disconnect() {}
      },
    );
    vi.spyOn(Element.prototype, "clientHeight", "get").mockImplementation(() => height);
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue(
      new DOMRect(0, 0, 450, 17.825),
    );
    const lines = Array<string>(1400).fill("abc");
    const code = (activeSearchLine: number | null) => (
      <VirtualCodeLines
        filePath="big.ts"
        lines={lines}
        sourceLength={5600}
        lang={null}
        targetLine={1000}
        endLine={1000}
        matchedLineSet={new Set()}
        activeSearchLine={activeSearchLine}
        searchJumpKey={0}
      />
    );
    const view = render(code(null));
    const box = view.container.firstElementChild as HTMLElement;
    expect(box.scrollTop).toBe(0);
    height = 600;
    act(measure);
    expect(box.scrollTop).toBeCloseTo(999 * 17.825 - 300);
    expect(box.querySelector('[data-code-line="1000"]')).not.toBeNull();
    view.rerender(code(300));
    expect(box.scrollTop).toBeCloseTo(299 * 17.825 - 300);
    view.rerender(code(null));
    box.scrollTop = 0;
    view.rerender(code(300));
    expect(box.scrollTop).toBeCloseTo(299 * 17.825 - 300);
    view.unmount();
    const visible = render(code(null));
    expect(visible.container.querySelector('[data-code-line="1000"]')).not.toBeNull();
  });

  it("全屏文件打开更多菜单后，Escape 只关闭最上层", () => {
    const file: FileContent = {
      path: "a.txt",
      content: "文件内容",
      binary: false,
      truncated: false,
      size: 4,
      mime_type: null,
      data_base64: null,
    };
    const view = render(
      <FilePreviewPane sessionId="s" file={file} onBack={vi.fn()} onRefresh={vi.fn()} />,
    );
    fireEvent.click(view.getByTitle("更多操作"));
    fireEvent.click(view.getByRole("menuitem", { name: "全屏阅读" }));
    fireEvent.click(view.getByTitle("更多操作"));
    expect(document.querySelector("[data-mesh-popover]")).not.toBeNull();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(document.querySelector("[data-mesh-popover]")).toBeNull();
    expect(view.getByTitle("退出全屏")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(view.queryByTitle("退出全屏")).toBeNull();
    expect(view.getByTitle("返回文件树")).toBeTruthy();
  });
});
