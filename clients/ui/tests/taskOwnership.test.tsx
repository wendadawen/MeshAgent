// 任务面板会话隔离与归属回归测试：切会话、断线、同名/同 ID 任务下的日志、进程列表与停止确认不串台。

import { act, cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { BgTaskInfo, Session, SessionProcessEntry } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { deferred, testTask } from "./fixtures/domain";

const makeTask = testTask;

function makeProc(pid: number, command: string, isRoot = false): SessionProcessEntry {
  return {
    pid,
    ppid: isRoot ? 1 : 100,
    command,
    cpu_percent_tenths: 12,
    memory_bytes: 16 * 1024 * 1024,
    elapsed: "00:10",
    is_root: isRoot,
  };
}

const makeLog = (task_id: string, log: string) => ({ task_id, log, truncated: false });

const makeChildSess = (parent: Session, id: string, title: string): Session =>
  makeSession({ id, title, provider: "codex", model: "gpt-5", parent_id: parent.id });

const bgChanged = (sessionId: string) =>
  emitWorkspaceEvent({
    seq: 1,
    ts: Date.now(),
    session_id: sessionId,
    event: { type: "bg_tasks_changed" },
  });

/** 展开任务日志与进程、进入停止二次确认，并触发一轮在途刷新。 */
async function armExpandedRefresh(
  view: ReturnType<typeof render>,
  sessionId: string,
  taskName: string,
  logText: string,
  procText: string,
) {
  fireEvent.click(view.getByText(taskName));
  await view.findByText(logText);
  fireEvent.click(view.getByText("进程"));
  await view.findByText(procText);
  await act(() => vi.advanceTimersByTimeAsync(5000));
  fireEvent.click(view.getByRole("button", { name: "停止" }));
  expect(view.getByRole("button", { name: "确认停止" })).toBeTruthy();
  act(() => bgChanged(sessionId));
  fireEvent.click(view.getByRole("button", { name: "刷新日志" }));
}

describe("TasksTab 会话归属、断线与同名/同 ID 隔离", () => {
  let stopBoot: (() => void) | null = null;
  let sessA: Session;
  let sessB: Session;

  beforeEach(async () => {
    useMesh.setState({ panels: {}, mode: "chat", toasts: [] });
    stopBoot = startConnection(createMockBridge());
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(1);
    });
    [sessA, sessB] = useMesh.getState().sessions as [Session, Session];
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("切会话后进程树恢复折叠不扫描，延迟返回的旧任务与旧进程列表不得覆盖新会话", async () => {
    const tasksA = deferred<BgTaskInfo[]>();
    const treeA = deferred<SessionProcessEntry[]>();
    const treeB = deferred<SessionProcessEntry[]>();

    const listTasksSpy = vi
      .spyOn(workspace, "listBgTasks")
      .mockImplementation((id) =>
        id === sessA.id
          ? tasksA.promise
          : Promise.resolve([makeTask({ id: "bg-b", name: "会话B任务" })]),
      );
    const listTreeSpy = vi
      .spyOn(workspace, "listSessionProcessTree")
      .mockImplementation((id) => (id === sessA.id ? treeA.promise : treeB.promise));

    const view = render(<TasksTab session={sessA} />);
    expect(listTreeSpy).not.toHaveBeenCalled();

    // 在会话 A 展开进程树，产生在途慢请求
    fireEvent.click(view.getByText("进程"));
    await waitFor(() => expect(listTreeSpy).toHaveBeenCalledWith(sessA.id));

    // 切到会话 B：应恢复折叠，不应自动扫描 B 的进程树
    view.rerender(<TasksTab session={sessB} />);
    await view.findByText("会话B任务");
    expect(listTreeSpy).toHaveBeenCalledTimes(1);
    expect(view.getByRole("button", { name: "进程" }).getAttribute("aria-expanded")).toBe("false");

    // 展开 B 的进程树并先返回 B 的进程（默认仅展示短进程名，点击后展开完整命令与 PID）
    fireEvent.click(view.getByText("进程"));
    await waitFor(() => expect(listTreeSpy).toHaveBeenCalledWith(sessB.id));
    await act(async () => {
      treeB.resolve([makeProc(202, "node server-b.js --port 4000")]);
    });
    await view.findByText("node server-b.js");
    expect(view.queryByText("node server-b.js --port 4000")).toBeNull();
    fireEvent.click(view.getByText("node server-b.js"));
    expect(view.getByText("node server-b.js --port 4000")).toBeTruthy();
    expect(view.getByText("PID 202")).toBeTruthy();

    // 延迟返回 A 的旧任务和旧进程树，均不得覆盖 B
    await act(async () => {
      tasksA.resolve([makeTask({ id: "bg-a", name: "会话A旧任务" })]);
      treeA.resolve([makeProc(101, "python stale-a.py --stale")]);
    });

    expect(view.getByText("会话B任务")).toBeTruthy();
    expect(view.queryByText("会话A旧任务")).toBeNull();
    expect(view.getByText("node server-b.js")).toBeTruthy();
    expect(view.queryByText("python stale-a.py")).toBeNull();
    expect(listTasksSpy).toHaveBeenCalledWith(sessB.id);
  });

  it("从父会话切到子会话遇到同 owner+id 任务时，清理展开日志、筛选词和停止二次确认，且保留搜索功能", async () => {
    const child = makeChildSess(sessA, "child-1", "子会话");
    useMesh.setState({ sessions: [sessA, child] });

    const sharedTask = makeTask({ id: "bg-shared", name: "共享子任务" });
    vi.spyOn(workspace, "listBgTasks").mockImplementation((id) =>
      Promise.resolve(id === child.id ? [sharedTask] : []),
    );

    const staleLog = deferred<ReturnType<typeof makeLog>>();
    vi.spyOn(workspace, "readBgTaskLog")
      .mockResolvedValueOnce(makeLog(sharedTask.id, "INFO boot\nERROR old failure"))
      .mockReturnValueOnce(staleLog.promise)
      .mockResolvedValue(makeLog(sharedTask.id, "step 1 ok\nWARN cache miss\nstep 2 done"));

    const view = render(<TasksTab session={sessA} />);
    await view.findByText("共享子任务");

    // 展开日志并输入筛选词
    fireEvent.click(view.getByText("共享子任务"));
    await view.findByText(/ERROR old failure/);
    const filterInput = view.getByLabelText("筛选后台任务日志");
    fireEvent.change(filterInput, { target: { value: "ERROR" } });
    expect(view.getByText(/匹配 1 \/ 2 行/)).toBeTruthy();

    // 触发一次未决的旧日志刷新，并进入“确认停止”待确认态
    fireEvent.click(view.getByRole("button", { name: "刷新日志" }));
    fireEvent.click(view.getByRole("button", { name: "停止" }));
    expect(view.getByRole("button", { name: "确认停止" })).toBeTruthy();

    // 切到子会话：即使任务 owner+id 完全一致，也应清理展开日志与二次确认
    view.rerender(<TasksTab session={child} />);
    await view.findByText("共享子任务");
    expect(view.queryByLabelText("筛选后台任务日志")).toBeNull();
    expect(view.queryByRole("button", { name: "确认停止" })).toBeNull();
    expect(view.getByRole("button", { name: "停止" })).toBeTruthy();

    // 父会话遗留的慢日志返回不得污染子会话
    await act(async () => {
      staleLog.resolve(makeLog(sharedTask.id, "STALE PARENT LOG"));
    });
    expect(view.queryByText(/STALE PARENT LOG/)).toBeNull();

    // 在子会话重新展开日志：旧筛选词已清空，且原本日志搜索与 Esc 清空正常保留
    fireEvent.click(view.getByText("共享子任务"));
    await view.findByText(/WARN cache miss/);
    const childFilter = view.getByLabelText("筛选后台任务日志") as HTMLInputElement;
    expect(childFilter.value).toBe("");

    fireEvent.change(childFilter, { target: { value: "warn miss" } });
    expect(view.getByText(/匹配 1 \/ 3 行/)).toBeTruthy();
    expect(view.queryByText(/step 1 ok/)).toBeNull();

    fireEvent.keyDown(childFilter, { key: "Escape" });
    expect(childFilter.value).toBe("");
    await view.findByText(/step 1 ok/);
  });

  it("主会话与子会话存在同名且相同 ID 任务时，停止确认、停止路由与竞态日志均按原始归属隔离", async () => {
    const child = makeChildSess(sessA, "child-s", "子任务会话");
    useMesh.setState({ sessions: [sessA, child] });

    const parentTask = makeTask({ id: "same-id", name: "同名构建任务", started_at: 2_000 });
    const childTask = makeTask({ id: "same-id", name: "同名构建任务", started_at: 1_000 });

    vi.spyOn(workspace, "listBgTasks").mockImplementation((id) =>
      Promise.resolve(id === sessA.id ? [parentTask] : id === child.id ? [childTask] : []),
    );

    const childLog = deferred<ReturnType<typeof makeLog>>();
    const parentLog = deferred<ReturnType<typeof makeLog>>();
    vi.spyOn(workspace, "readBgTaskLog").mockImplementation((id, taskId) => {
      expect(taskId).toBe("same-id");
      return id === child.id ? childLog.promise : parentLog.promise;
    });
    const stopSpy = vi.spyOn(workspace, "stopBgTask").mockResolvedValue(undefined);

    const view = render(<TasksTab session={sessA} />);
    await view.findByText("子任务会话");
    const [parentRow, childRow] = view
      .getAllByText("同名构建任务")
      .map((name) => name.closest("button")?.parentElement?.parentElement);
    if (!parentRow || !childRow) throw new Error("未找到任务行");
    expect(within(parentRow).queryByText("子任务会话")).toBeNull();
    expect(within(childRow).getByText("子任务会话")).toBeTruthy();

    // 点击子会话行的停止，只有子会话行进入确认态，主会话行保持“停止”
    fireEvent.click(within(childRow).getByRole("button", { name: "停止" }));
    expect(within(childRow).getByRole("button", { name: "确认停止" })).toBeTruthy();
    expect(within(parentRow).getByRole("button", { name: "停止" })).toBeTruthy();
    expect(within(parentRow).queryByRole("button", { name: "确认停止" })).toBeNull();

    // 确认停止只路由到子会话原始归属
    fireEvent.click(within(childRow).getByRole("button", { name: "确认停止" }));
    await waitFor(() => expect(stopSpy).toHaveBeenCalledExactlyOnceWith(child.id, "same-id"));

    // 先点开子会话日志（慢），再改点主会话日志（快），最后子会话慢日志到达不得覆盖主会话日志
    fireEvent.click(within(childRow).getByText("同名构建任务"));
    fireEvent.click(within(parentRow).getByText("同名构建任务"));
    await act(async () => {
      parentLog.resolve(makeLog("same-id", "PARENT LOG CONTENT"));
    });
    await within(parentRow).findByText("PARENT LOG CONTENT");

    await act(async () => {
      childLog.resolve(makeLog("same-id", "CHILD LOG CONTENT"));
    });
    expect(within(parentRow).getByText("PARENT LOG CONTENT")).toBeTruthy();
    expect(view.queryByText("CHILD LOG CONTENT")).toBeNull();
  });

  it("切会话时正在执行中的停止任务和终止进程完成后，不得把旧会话列表刷回新会话", async () => {
    vi.spyOn(workspace, "listBgTasks").mockImplementation((id) =>
      Promise.resolve([
        id === sessA.id
          ? makeTask({ id: "t-a", name: "旧会话任务A" })
          : makeTask({ id: "t-b", name: "新会话任务B" }),
      ]),
    );
    vi.spyOn(workspace, "listSessionProcessTree").mockImplementation((id) =>
      Promise.resolve([
        id === sessA.id
          ? makeProc(501, "python worker-a.py --id 1")
          : makeProc(602, "node fresh-b.js --port 3000"),
      ]),
    );

    const stopPending = deferred<void>();
    const killPending = deferred<void>();
    vi.spyOn(workspace, "stopBgTask").mockReturnValue(stopPending.promise);
    vi.spyOn(workspace, "killSessionProcess").mockReturnValue(killPending.promise);

    const view = render(<TasksTab session={sessA} />);
    await view.findByText("旧会话任务A");
    fireEvent.click(view.getByText("进程"));
    await view.findByText("python worker-a.py");

    // 发起停止后台任务和终止进程（都在途未完成）
    fireEvent.click(view.getByRole("button", { name: "停止" }));
    fireEvent.click(view.getByRole("button", { name: "确认停止" }));
    fireEvent.click(view.getByText("终止"));
    fireEvent.click(view.getByText("确认终止"));

    // 立即切换到会话 B 并展开 B 的进程树
    view.rerender(<TasksTab session={sessB} />);
    await view.findByText("新会话任务B");
    fireEvent.click(view.getByText("进程"));
    await view.findByText("node fresh-b.js");

    // 会话 A 的停止/终止请求延迟完成，不得调用旧闭包把 A 的任务/进程刷进 B
    await act(async () => {
      stopPending.resolve(undefined);
      killPending.resolve(undefined);
    });

    await waitFor(() => {
      expect(view.getByText("新会话任务B")).toBeTruthy();
      expect(view.getByText("node fresh-b.js")).toBeTruthy();
    });
    expect(view.queryByText("旧会话任务A")).toBeNull();
    expect(view.queryByText("python worker-a.py")).toBeNull();
  });

  it("断线时清理列表、日志与停止确认并丢弃迟到响应，重连后恢复正常且折叠态不扫描进程树", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const staleTasks = deferred<BgTaskInfo[]>();
    const staleLog = deferred<ReturnType<typeof makeLog>>();
    const staleTree = deferred<SessionProcessEntry[]>();

    vi.spyOn(workspace, "listBgTasks")
      .mockResolvedValueOnce([makeTask({ id: "t1", name: "初始任务" })])
      .mockReturnValueOnce(staleTasks.promise)
      .mockResolvedValue([makeTask({ id: "t2", name: "重连后新任务" })]);
    vi.spyOn(workspace, "readBgTaskLog")
      .mockResolvedValueOnce(makeLog("t1", "initial log"))
      .mockReturnValue(staleLog.promise);
    const treeSpy = vi
      .spyOn(workspace, "listSessionProcessTree")
      .mockResolvedValueOnce([makeProc(700, "cargo watch --exec check")])
      .mockReturnValue(staleTree.promise);

    const connectedState = useMesh.getState().connection;
    const view = render(<TasksTab session={sessA} />);
    await view.findByText("初始任务");
    await armExpandedRefresh(view, sessA.id, "初始任务", "initial log", "cargo watch");

    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });

    // 断线后旧列表、日志、进程树展开态与二次确认已清空
    expect(view.queryByText("初始任务")).toBeNull();
    expect(view.queryByText("initial log")).toBeNull();
    expect(view.queryByText("cargo watch")).toBeNull();
    expect(view.queryByRole("button", { name: "确认停止" })).toBeNull();
    expect(view.getByRole("button", { name: "进程" }).getAttribute("aria-expanded")).toBe("false");

    // 断线前的旧请求延迟返回，均不得写入页面
    const treeCallsBeforeReconnect = treeSpy.mock.calls.length;
    await act(async () => {
      staleTasks.resolve([makeTask({ id: "t-stale", name: "断线前迟到任务" })]);
      staleLog.resolve(makeLog("t1", "STALE DISCONNECTED LOG"));
      staleTree.resolve([makeProc(701, "stale-proc --old")]);
    });

    expect(view.queryByText("断线前迟到任务")).toBeNull();
    expect(view.queryByText("STALE DISCONNECTED LOG")).toBeNull();
    expect(view.queryByText("stale-proc")).toBeNull();

    // 重连后自动拉取最新任务，且进程树保持折叠不扫描
    act(() => {
      useMesh.setState({ connection: connectedState });
    });
    await view.findByText("重连后新任务");
    expect(view.queryByRole("button", { name: "确认停止" })).toBeNull();
    expect(treeSpy).toHaveBeenCalledTimes(treeCallsBeforeReconnect);
  });

  it("相同 session.id 切换 Hub 时，重置旧态且旧 Hub 迟到响应与报错不得污染新 Hub", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    useMesh.setState({ hubId: "hub-a", toasts: [] });

    const staleTasks = deferred<BgTaskInfo[]>();
    const staleLog = deferred<ReturnType<typeof makeLog>>();
    const staleTree = deferred<SessionProcessEntry[]>();

    vi.spyOn(workspace, "listBgTasks")
      .mockResolvedValueOnce([makeTask({ id: "t1", name: "HubA任务" })])
      .mockReturnValueOnce(staleTasks.promise)
      .mockResolvedValue([makeTask({ id: "t1", name: "HubB任务" })]);
    vi.spyOn(workspace, "readBgTaskLog")
      .mockResolvedValueOnce(makeLog("t1", "hub-a log"))
      .mockReturnValue(staleLog.promise);
    const treeSpy = vi
      .spyOn(workspace, "listSessionProcessTree")
      .mockResolvedValueOnce([makeProc(901, "node hub-a.js --a")])
      .mockReturnValueOnce(staleTree.promise)
      .mockResolvedValue([makeProc(902, "node hub-b.js --b")]);

    const view = render(<TasksTab session={sessA} />);
    await view.findByText("HubA任务");
    await armExpandedRefresh(view, sessA.id, "HubA任务", "hub-a log", "node hub-a.js");

    // 切换到 Hub B（session.id 完全一致）：应天然重建并默认折叠不扫描
    const treeCallsOnHubA = treeSpy.mock.calls.length;
    act(() => {
      useMesh.setState({ hubId: "hub-b" });
    });

    await view.findByText("HubB任务");
    expect(view.queryByText("HubA任务")).toBeNull();
    expect(view.queryByText("hub-a log")).toBeNull();
    expect(view.queryByRole("button", { name: "确认停止" })).toBeNull();
    expect(treeSpy).toHaveBeenCalledTimes(treeCallsOnHubA);

    // 展开 Hub B 进程树后，让 Hub A 迟到响应（含失败 reject）到达，均不得污染或弹错
    fireEvent.click(view.getByText("进程"));
    await view.findByText("node hub-b.js");
    await act(async () => {
      staleTasks.reject(new Error("hub-a timeout"));
      staleLog.resolve(makeLog("t1", "STALE HUB-A LOG"));
      staleTree.resolve([makeProc(903, "python hub-a-stale.py --old")]);
    });

    expect(view.getByText("HubB任务")).toBeTruthy();
    expect(view.getByText("node hub-b.js")).toBeTruthy();
    expect(view.queryByText("STALE HUB-A LOG")).toBeNull();
    expect(view.queryByText("python hub-a-stale.py")).toBeNull();
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("跨会话遇到相同 PID 或折叠进程树时，进程终止二次确认被清除且不串台", async () => {
    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([]);
    vi.spyOn(workspace, "listSessionProcessTree").mockImplementation((id) =>
      Promise.resolve([
        makeProc(8888, id === sessA.id ? "node worker-a.js --a" : "node worker-b.js --b"),
      ]),
    );
    const killSpy = vi.spyOn(workspace, "killSessionProcess").mockResolvedValue(undefined);

    const view = render(<TasksTab session={sessA} />);
    fireEvent.click(view.getByText("进程"));
    await view.findByText("node worker-a.js");
    fireEvent.click(view.getByText("终止"));
    expect(view.getByText("确认终止")).toBeTruthy();

    // 切到会话 B 再展开进程树：即使 PID 相同，也不能直接处于“确认终止”态
    view.rerender(<TasksTab session={sessB} />);
    fireEvent.click(view.getByText("进程"));
    await view.findByText("node worker-b.js");
    expect(view.queryByText("确认终止")).toBeNull();
    expect(view.getByText("终止")).toBeTruthy();

    // 在 B 点击一次进入确认态，再折叠进程树并重新展开，确认态应被清空
    fireEvent.click(view.getByText("终止"));
    expect(view.getByText("确认终止")).toBeTruthy();
    fireEvent.click(view.getByText("进程"));
    fireEvent.click(view.getByText("进程"));
    await view.findByText("node worker-b.js");
    expect(view.queryByText("确认终止")).toBeNull();
    expect(killSpy).not.toHaveBeenCalled();
  });

  it("进程树默认隐藏 MeshAgent 内置基础设施进程，支持低调切换显示并点击展开完整命令", async () => {
    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([]);
    vi.spyOn(workspace, "listSessionProcessTree").mockResolvedValue([
      makeProc(100, "codex --workspace /tmp", true),
      makeProc(101, "/Applications/MeshAgent.app/Contents/MacOS/meshagent mcp-bridge --port 1"),
      makeProc(102, "/Applications/MeshAgent.app/Contents/MacOS/meshagent browser-mcp"),
      makeProc(103, "node /opt/bg-mcp/index.js"),
      makeProc(104, "npx @playwright/mcp --cdp-endpoint http://127.0.0.1:9222"),
      makeProc(
        105,
        "node /Users/me/.npm/_npx/abc/node_modules/.bin/playwright-mcp --cdp-endpoint http://127.0.0.1:9222",
      ),
      makeProc(106, "vite --port 5173"),
    ]);

    const view = render(<TasksTab session={sessA} />);
    fireEvent.click(view.getByText("进程"));
    await view.findByText("vite");
    expect(view.queryByText(/mcp-bridge/)).toBeNull();
    expect(view.queryByText(/browser-mcp/)).toBeNull();
    expect(view.queryByText(/bg-mcp/)).toBeNull();
    expect(view.queryByText(/@playwright\/mcp/)).toBeNull();
    expect(view.queryByText(/playwright-mcp/)).toBeNull();

    fireEvent.click(view.getByText("显示内置进程（5）"));
    expect(view.getByText("meshagent mcp-bridge")).toBeTruthy();
    expect(view.getByText("meshagent browser-mcp")).toBeTruthy();
    expect(view.getByText("node playwright-mcp")).toBeTruthy();
    expect(view.getByText("隐藏内置进程（5）")).toBeTruthy();
  });
});
