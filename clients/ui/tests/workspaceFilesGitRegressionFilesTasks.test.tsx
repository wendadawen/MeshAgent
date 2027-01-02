// 工作区文件树、上下文菜单、路径面包屑、后台任务与工作区标签语义回归测试。

import { StrictMode } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useMesh } from "../src/state/store";
import type { BgTaskInfo, FileEntry, SessionProcessEntry } from "../src/state/types";
import { openWorkspaceFile } from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import { FileContextMenu } from "../src/views/workspace/FileContextMenu";
import { FileTree } from "../src/views/workspace/FileTree";
import { FilesTab } from "../src/views/workspace/FilesTab";
import { PathBreadcrumbs } from "../src/views/workspace/PathBreadcrumbs";
import { TaskLog } from "../src/views/workspace/TaskItemRow";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { Workspace } from "../src/views/workspace/Workspace";
import {
  bgTimingText,
  processDepths,
  validListeningPorts,
} from "../src/views/workspace/TaskItemRow";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState, testFile, testSession, testTask } from "./fixtures/domain";

function makeTask(id: string, status: BgTaskInfo["status"]): BgTaskInfo {
  return {
    id,
    kind: "command",
    name: `task-${id}`,
    command: "echo hi",
    status,
    started_at: 1_700_000_000,
    finished_at: status === "running" ? null : 1_700_000_010,
    exit_code: status === "running" ? null : 0,
    pid: status === "running" ? 1234 : null,
    fire_at: null,
  };
}

beforeEach(() => {
  resetMeshState({ hubId: "hub-1", connection: testConnectedState("hub-1", "Hub 1") });
});

afterEach(() => {
  cleanup();
  localStorage.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("FilesTab、FileTree、FileContextMenu 与 PathBreadcrumbs 回归", () => {
  it("StrictMode 双挂载正常加载目录树，且预览态下隐藏切回不重复发 listWorkspaceFiles", async () => {
    const listSpy = vi.spyOn(workspace, "listWorkspaceFiles").mockImplementation(async () => {
      await Promise.resolve();
      return {
        path: "",
        entries: [{ name: "README.md", path: "README.md", is_dir: false, size: 12 }],
      };
    });
    vi.spyOn(workspace, "readWorkspaceFile").mockResolvedValue(testFile("README.md", "# Readme"));

    const session = testSession({ id: "s1", title: "S1", cwd: "/repo" });
    const strict = render(
      <StrictMode>
        <FilesTab session={session} />
      </StrictMode>,
    );
    expect(await screen.findByText("README.md")).toBeTruthy();
    expect(listSpy.mock.calls.length).toBeGreaterThanOrEqual(2);
    strict.unmount();

    listSpy.mockClear();
    const { rerender } = render(<FilesTab session={session} active />);
    await screen.findByText("README.md");
    const callsAfterMount = listSpy.mock.calls.length;

    act(() => openWorkspaceFile("s1", "README.md"));
    await screen.findByTitle("返回对话");

    rerender(<FilesTab session={session} active={false} />);
    rerender(<FilesTab session={session} active />);
    await Promise.resolve();
    expect(listSpy.mock.calls.length).toBe(callsAfterMount);
  });

  it("搜索词变更且新搜索失败时清空旧匹配结果", async () => {
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({
      path: "",
      entries: [{ name: "a.ts", path: "a.ts", is_dir: false, size: 10 }],
    });
    const searchSpy = vi
      .spyOn(workspace, "searchWorkspaceFiles")
      .mockResolvedValueOnce({
        matches: [{ path: "a.ts", line: 1, preview: "ALPHA_MATCH" }],
        truncated: false,
      })
      .mockRejectedValueOnce({ code: "unknown", detail: "search boom" });

    render(<FilesTab session={testSession({ id: "s1", title: "S1", cwd: "/repo" })} />);
    await screen.findByText("a.ts");

    const input = screen.getByPlaceholderText("搜索");
    fireEvent.change(input, { target: { value: "alpha" } });
    expect(await screen.findByText("ALPHA_MATCH")).toBeTruthy();

    fireEvent.change(input, { target: { value: "beta" } });
    await waitFor(() => expect(searchSpy).toHaveBeenLastCalledWith("s1", "beta"));
    await waitFor(() => expect(screen.queryByText("ALPHA_MATCH")).toBeNull());
  });

  it("FileTree 与 PathBreadcrumbs 转义 BiDi/零宽字符、支持键盘导航、按元素锚定键盘右键并响应 resize", () => {
    const entries: Record<string, FileEntry[]> = {
      "": [
        { name: "src", path: "src", is_dir: true, size: 0 },
        { name: "index\u200b.ts", path: "index\u200b.ts", is_dir: false, size: 5 },
        { name: "invoice_\u202Efdp.exe", path: "invoice_\u202Efdp.exe", is_dir: false, size: 10 },
      ],
      src: [{ name: "main.ts", path: "src/main.ts", is_dir: false, size: 8 }],
    };
    const onToggle = vi.fn();
    const onCtx = vi.fn();
    const treeView = render(
      <FileTree
        tree={entries}
        expanded={{ src: true }}
        loadingDir={{}}
        filter={{ dirtyOnly: false, showHidden: true }}
        onToggle={onToggle}
        onOpen={() => {}}
        onContextMenu={onCtx}
      />,
    );

    const items = screen.getAllByRole("treeitem");
    expect(items.length).toBe(4);
    expect(items[0]?.getAttribute("aria-level")).toBe("1");
    expect(items[0]?.getAttribute("aria-expanded")).toBe("true");
    expect(items[1]?.getAttribute("aria-level")).toBe("2");
    expect(items[2]?.getAttribute("aria-level")).toBe("1");
    expect(screen.getByText("index[U+200B].ts").tagName.toLowerCase()).toBe("bdi");
    expect(treeView.container.textContent).toContain("[U+202E]");
    expect(treeView.container.textContent).not.toContain("\u202E");

    items[0]!.focus();
    fireEvent.keyDown(items[0]!, { key: "ArrowRight" });
    expect(document.activeElement).toBe(items[1]);
    fireEvent.keyDown(items[1]!, { key: "ArrowLeft" });
    expect(document.activeElement).toBe(items[0]);
    fireEvent.keyDown(items[0]!, { key: "End" });
    expect(document.activeElement).toBe(items[3]);
    fireEvent.keyDown(items[3]!, { key: "Home" });
    expect(document.activeElement).toBe(items[0]);
    fireEvent.keyDown(items[0]!, { key: "ArrowLeft" });
    expect(onToggle).toHaveBeenCalledTimes(1);

    // 模拟键盘右键 (0,0) 锚定到元素矩形而非视口左上角
    vi.spyOn(items[0]!, "getBoundingClientRect").mockReturnValue(new DOMRect(100, 50, 200, 30));
    fireEvent.contextMenu(items[0]!, { clientX: 0, clientY: 0 });
    expect(onCtx).toHaveBeenCalledWith(expect.objectContaining({ path: "src" }), 124, 80);
    treeView.unmount();

    // PathBreadcrumbs 转义 BiDi 并响应容器 resize 对齐末尾文件名
    let roCallback: ResizeObserverCallback | null = null;
    vi.stubGlobal(
      "ResizeObserver",
      class {
        constructor(cb: ResizeObserverCallback) {
          roCallback = cb;
        }
        observe() {}
        disconnect() {}
      },
    );
    const crumb = render(
      <PathBreadcrumbs path={"crates/server/invoice_\u202Efdp.exe"} onSelectDir={() => {}} />,
    );
    expect(crumb.container.textContent).toContain("[U+202E]");
    expect(crumb.container.textContent).not.toContain("\u202E");
    const el = crumb.container.querySelector("[data-path-breadcrumbs]") as HTMLDivElement;
    Object.defineProperty(el, "scrollWidth", { value: 420, configurable: true });
    Object.defineProperty(el, "clientWidth", { value: 200, configurable: true });
    el.scrollLeft = 0;
    act(() => roCallback?.([], {} as unknown as ResizeObserver));
    expect(el.scrollLeft).toBe(420);
  });

  it("FileContextMenu 外部点击或 prevFocus 在 inert 祖先内时不抢回焦点", () => {
    const prevBtn = document.createElement("button");
    const externalInput = document.createElement("input");
    document.body.append(prevBtn, externalInput);
    prevBtn.focus();

    const first = render(
      <FileContextMenu
        menu={{ entry: { name: "a.ts", path: "a.ts", is_dir: false, size: 1 }, x: 10, y: 10 }}
        onClose={vi.fn()}
        onCopyPath={() => {}}
        onInsertRef={() => {}}
      />,
    );
    fireEvent.pointerDown(externalInput);
    externalInput.focus();
    first.unmount();
    expect(document.activeElement).toBe(externalInput);

    const inertWrap = document.createElement("div");
    inertWrap.setAttribute("inert", "");
    const inertBtn = document.createElement("button");
    inertWrap.appendChild(inertBtn);
    document.body.appendChild(inertWrap);
    inertBtn.focus();

    const second = render(
      <FileContextMenu
        menu={{ entry: { name: "a.ts", path: "a.ts", is_dir: false, size: 1 }, x: 10, y: 10 }}
        onClose={vi.fn()}
        onCopyPath={() => {}}
        onInsertRef={() => {}}
      />,
    );
    second.unmount();
    expect(document.activeElement).not.toBe(inertBtn);

    prevBtn.remove();
    externalInput.remove();
    inertWrap.remove();
  });

  it("FileTree 零尺寸 rAF 不消耗对齐 tick，尺寸就绪后补对齐；expandDirtyDirs 校验顶层全覆盖", async () => {
    const rafQueue: FrameRequestCallback[] = [];
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => undefined);

    const scroller = document.createElement("div");
    scroller.scrollTop = 0;
    let scrollerH = 0;
    vi.spyOn(scroller, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 0, 200, scrollerH),
    );
    const tree = {
      "": [
        { name: "a", path: "a", is_dir: true, size: 0 },
        { name: "b", path: "b", is_dir: true, size: 0 },
      ],
    };
    const renderTree = (visible: boolean) => (
      <FileTree
        tree={tree}
        expanded={{}}
        loadingDir={{}}
        filter={{ dirtyOnly: false, showHidden: true }}
        visible={visible}
        focusDir={{ path: "b", tick: 1 }}
        scrollRef={{ current: scroller }}
        onToggle={vi.fn()}
        onOpen={vi.fn()}
      />
    );
    const view = render(renderTree(true), { container: scroller });
    const target = scroller.querySelector<HTMLElement>('[data-focus-dir="true"]')!;
    vi.spyOn(target, "getBoundingClientRect").mockImplementation(
      () => new DOMRect(0, 120, 200, 28),
    );
    act(() => rafQueue.shift()?.(16));
    expect(scroller.scrollTop).toBe(0);

    scrollerH = 300;
    view.rerender(renderTree(false));
    view.rerender(renderTree(true));
    act(() => rafQueue.shift()?.(32));
    expect(scroller.scrollTop).toBe(92);
    view.unmount();

    // dirty_dirs 缺少顶层脏目录 b 时回退 BFS 展开 b
    const session = testSession({ id: "s-dirty", cwd: "/repo" });
    resetMeshState({
      hubId: "hub-d",
      connection: testConnectedState("hub-d", "Hub"),
      sessions: [session],
    });
    const listSpy = vi
      .spyOn(workspace, "listWorkspaceFiles")
      .mockImplementation(async (_sid, p) => {
        if (!p) {
          return {
            path: "",
            entries: [
              { name: "a", path: "a", is_dir: true, size: 0, git_status: "M" },
              { name: "b", path: "b", is_dir: true, size: 0, git_status: "M" },
            ],
          };
        }
        if (p === "a") {
          return {
            path: "a",
            entries: [{ name: "sub", path: "a/sub", is_dir: true, size: 0, git_status: "M" }],
          };
        }
        return {
          path: p,
          entries: [{ name: "f.ts", path: `${p}/f.ts`, is_dir: false, size: 1, git_status: "M" }],
        };
      });
    vi.spyOn(workspace, "loadGitGraph").mockResolvedValue({
      branch: "main",
      dirty_files: [],
      dirty_dirs: ["a", "a/sub"],
      branches: [],
      commits: [],
    });
    render(<FilesTab session={session} active />);
    await screen.findByText("b");
    fireEvent.click(screen.getByTitle("目录操作"));
    fireEvent.click(screen.getByRole("menuitem", { name: "仅看 Git 改动" }));
    await waitFor(() => expect(listSpy).toHaveBeenCalledWith("s-dirty", "b"));
  });
});

describe("TasksTab、TaskLog、taskHelpers 与 Workspace 标签语义回归", () => {
  it("bgTimingText、validListeningPorts 与 processDepths 边界防护", () => {
    const timerTask: BgTaskInfo = {
      id: "t1",
      name: "timer",
      kind: "timer",
      status: "running",
      command: "",
      pid: null,
      started_at: 1000,
      finished_at: null,
      fire_at: 1500,
      exit_code: null,
    };
    expect(bgTimingText(timerTask, 1000)).toBe("剩余 1s");
    expect(bgTimingText({ ...timerTask, started_at: Number.NaN, fire_at: null }, 1000)).toBe("—");
    expect(validListeningPorts([0, -1, 70000, 3000, 3000, 8080, 1.5])).toEqual([3000, 8080]);

    const proc = (pid: number, ppid: number, isRoot = false): SessionProcessEntry => ({
      pid,
      ppid,
      command: "node app.js",
      cpu_percent_tenths: 0,
      memory_bytes: 0,
      elapsed: "1s",
      is_root: isRoot,
      listening_ports: [],
    });
    const depths = processDepths(
      [proc(1, 0, true), proc(2, 1), proc(3, 2)],
      [proc(1, 0, true), proc(3, 2)],
    );
    expect(depths.get(1)).toBe(0);
    expect(depths.get(3)).toBe(2);

    const cyclicDepths = processDepths([proc(10, 11), proc(11, 10)]);
    expect(cyclicDepths.get(10)).toBe(0);
    expect(cyclicDepths.get(11)).toBe(0);
  });

  it("日志打开停在最底部并跟随，往上滑就不动，回到底部再换上最新内容", async () => {
    vi.spyOn(Element.prototype, "scrollHeight", "get").mockReturnValue(1000);
    vi.spyOn(Element.prototype, "clientHeight", "get").mockReturnValue(200);
    const reply = (log: string) => ({ task_id: "t1", log, truncated: true });
    const read = vi
      .spyOn(workspace, "readBgTaskLog")
      .mockResolvedValueOnce(reply("a\nb"))
      .mockResolvedValueOnce(reply("a\nb\nc"))
      .mockResolvedValue(reply("c\nd"));
    const task = { ...makeTask("t1", "completed"), owner: "s1" };
    const view = render(<TaskLog task={task} />);
    const pre = view.container.querySelector("pre")!;
    await waitFor(() => expect(pre.textContent).toBe("a\nb"));
    expect(pre.scrollTop).toBe(1000);

    pre.scrollTop = 100;
    fireEvent.scroll(pre);
    view.rerender(<TaskLog task={task} syncTick={1} />);
    await waitFor(() => expect(pre.textContent).toBe("a\nb\nc"));
    expect(pre.scrollTop).toBe(100);

    // 开头被裁掉的新日志先不换，避免正在看的行移位。
    view.rerender(<TaskLog task={task} syncTick={2} />);
    await waitFor(() => expect(read).toHaveBeenCalledTimes(3));
    await act(() => Promise.resolve());
    expect(pre.textContent).toBe("a\nb\nc");

    pre.scrollTop = 800;
    fireEvent.scroll(pre);
    expect(pre.textContent).toBe("c\nd");
    expect(pre.scrollTop).toBe(1000);
  });

  it("任务行失败显示退出码，点开看完整命令；定时任务没有日志", async () => {
    const s1 = testSession({ id: "s1" });
    useMesh.setState({ sessions: [s1] });
    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([
      testTask({ id: "f", name: "构建", command: "make release", status: "failed", exit_code: 1 }),
      testTask({ id: "t", name: "提醒", command: "看发版结果", kind: "timer" }),
    ]);
    const logs = vi.spyOn(workspace, "readBgTaskLog");
    render(<TasksTab session={s1} />);

    fireEvent.click(await screen.findByText("提醒"));
    expect(screen.getByText("看发版结果")).toBeTruthy();
    expect(logs).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: /已结束/ }));
    expect(screen.getByText("退出 1")).toBeTruthy();
    expect(screen.queryByText("make release")).toBeNull();
  });

  it("多子会话读取失败在原处合并成一条并可重试；手动折叠已结束后新任务归入不强行重展开", async () => {
    const parent = testSession({ id: "parent" });
    const child1 = testSession({ id: "child-1", parent_id: "parent" });
    const child2 = testSession({ id: "child-2", parent_id: "parent" });
    useMesh.setState({ sessions: [parent, child1, child2] });
    const failing = vi.spyOn(workspace, "listBgTasks").mockImplementation(async (sid) => {
      throw { code: "unknown", detail: `failed-${sid}` };
    });

    const errView = render(<TasksTab session={parent} />);
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("3 个会话任务读取失败");
    expect(screen.queryByText("暂无后台任务")).toBeNull();
    expect(useMesh.getState().toasts).toHaveLength(0);
    failing.mockResolvedValue([]);
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(await screen.findByText("暂无后台任务")).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    errView.unmount();
    vi.restoreAllMocks();

    const s1 = testSession({ id: "s1" });
    useMesh.setState({ sessions: [s1], toasts: [] });
    const listSpy = vi
      .spyOn(workspace, "listBgTasks")
      .mockResolvedValueOnce([makeTask("t1", "completed"), makeTask("t2", "running")]);
    vi.spyOn(workspace, "readBgTaskLog").mockResolvedValue({
      task_id: "t1",
      log: "ok",
      truncated: false,
    });

    render(<TasksTab session={s1} />);
    const histToggle = await screen.findByRole("button", { name: /已结束/ });
    fireEvent.click(histToggle);
    expect(await screen.findByText("task-t1")).toBeTruthy();

    fireEvent.click(screen.getByText("task-t1"));
    fireEvent.click(histToggle);
    expect(histToggle.getAttribute("aria-expanded")).toBe("false");

    listSpy.mockResolvedValueOnce([makeTask("t1", "completed"), makeTask("t2", "completed")]);
    act(() =>
      emitWorkspaceEvent({
        seq: 1,
        ts: Date.now(),
        session_id: "s1",
        event: { type: "bg_tasks_changed" },
      }),
    );
    await waitFor(() => expect(listSpy).toHaveBeenCalledTimes(2));
    expect(screen.getByRole("button", { name: /已结束/ }).getAttribute("aria-expanded")).toBe(
      "false",
    );
  });

  it("TaskLog 首载与后续刷新失败均内联报错且不重复弹 Toast；Workspace 固定标签具备 tablist/tab 语义", async () => {
    const readSpy = vi
      .spyOn(workspace, "readBgTaskLog")
      .mockRejectedValueOnce(new Error("boom"))
      .mockResolvedValueOnce({ task_id: "t1", log: "line 1", truncated: false })
      .mockResolvedValueOnce({ task_id: "t1", log: "line 1", truncated: false })
      .mockRejectedValueOnce({ code: "io_error", detail: "disk offline" });

    const first = render(<TaskLog task={{ ...makeTask("t1", "completed"), owner: "s1" }} active />);
    expect(await screen.findByText(/日志读取失败/)).toBeTruthy();
    // 已结束的任务不轮询，原处给重试。
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(await screen.findByText("line 1")).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
    first.unmount();

    const second = render(<TaskLog task={{ ...makeTask("t1", "completed"), owner: "s1" }} />);
    await screen.findByText("line 1");
    const toastsBefore = useMesh.getState().toasts.length;
    second.rerender(
      <TaskLog task={{ ...makeTask("t1", "completed"), owner: "s1" }} syncTick={1} />,
    );
    await waitFor(() => expect(readSpy).toHaveBeenCalledTimes(4));
    expect(await screen.findByRole("alert")).toBeTruthy();
    expect(screen.getByText(/disk offline/)).toBeTruthy();
    expect(useMesh.getState().toasts.length).toBe(toastsBefore);
    second.unmount();

    const s1 = testSession({ id: "s1", cwd: "/repo" });
    useMesh.setState({
      mode: "chat",
      sessions: [s1],
      activeId: "s1",
      panels: { s1: { open: true, tab: "files" } },
    });
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    const { container } = render(<Workspace narrow={false} />);
    const tablist = screen.getByRole("tablist", { name: "工作区标签页" });
    const tabs = tablist.querySelectorAll('[role="tab"]');
    expect(tabs.length).toBe(4);
    expect(tabs[0]?.getAttribute("aria-selected")).toBe("true");
    expect(container.querySelector('[class*="tabStrip"]')?.contains(tablist)).toBe(true);
  });

  it("工作区任务标签显示活跃数，已结束折叠行显示失败数与结束时间，进程折叠行预显摘要", async () => {
    const now = Date.now();
    const parent = testSession({ id: "s-main", cwd: "/repo", active_bg_tasks: 2 });
    const child = testSession({
      id: "s-child",
      parent_id: "s-main",
      cwd: "/repo",
      active_bg_tasks: 1,
    });
    useMesh.setState({
      mode: "chat",
      sessions: [parent, child],
      activeId: "s-main",
      panels: { "s-main": { open: true, tab: "tasks" } },
    });
    vi.spyOn(workspace, "listBgTasks").mockImplementation(async (sid) =>
      sid === "s-main"
        ? [
            testTask({
              id: "h1",
              name: "完成构建",
              status: "completed",
              exit_code: 0,
              started_at: now - 14 * 60_000,
              finished_at: now - 12 * 60_000,
            }),
            testTask({
              id: "h2",
              name: "单测失败",
              status: "failed",
              exit_code: 1,
              started_at: now - 10 * 60_000,
              finished_at: now - 9 * 60_000,
            }),
            testTask({
              id: "h3",
              name: "打包失败",
              status: "failed",
              exit_code: 2,
              started_at: now - 5 * 60_000,
              finished_at: now - 5 * 60_000 + 30_000,
            }),
          ]
        : [],
    );
    vi.spyOn(workspace, "listSessionProcessTree").mockResolvedValue([
      {
        pid: 101,
        ppid: 1,
        command: "node dev.js",
        cpu_percent_tenths: 12,
        memory_bytes: 200 * 1024 * 1024,
        elapsed: "10m",
        is_root: false,
        listening_ports: [5202],
      },
      {
        pid: 102,
        ppid: 101,
        command: "vite --port 5202",
        cpu_percent_tenths: 5,
        memory_bytes: 426 * 1024 * 1024,
        elapsed: "9m",
        is_root: false,
        listening_ports: [5202],
      },
    ]);

    render(<Workspace narrow={false} />);
    expect(screen.getByRole("tab", { name: "任务 3" })).toBeTruthy();

    const histBtn = await screen.findByRole("button", { name: /已结束/ });
    expect(histBtn.textContent).toContain("已结束");
    expect(histBtn.textContent).toContain("3");
    expect(histBtn.textContent).toContain("2 失败");

    const procBtn = await screen.findByRole("button", { name: /626 MB/ });
    expect(procBtn.getAttribute("aria-expanded")).toBe("false");
    expect(procBtn.textContent).toContain("2");
    expect(procBtn.textContent).toContain("626 MB");
    expect(procBtn.textContent).toContain(":5202");

    fireEvent.click(histBtn);
    expect(screen.getByText("2m00s · 12m 前")).toBeTruthy();
  });
});
