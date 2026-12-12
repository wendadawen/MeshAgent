// 任务面板会话隔离与归属回归测试：切会话、断线、同名/同 ID 任务下的日志、进程列表与停止确认不串台。

import { act, cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import type { BgTaskInfo, Session, SessionProcessEntry } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { TasksTab } from "../src/views/workspace/TasksTab";

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
  reject: (reason?: unknown) => void;
}

function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makeTask(partial: Partial<BgTaskInfo> & { id: string; name: string }): BgTaskInfo {
  return {
    kind: "command",
    command: `run ${partial.name}`,
    status: "running",
    pid: 1001,
    exit_code: null,
    started_at: 1_700_000_000_000,
    finished_at: null,
    fire_at: null,
    log_preview: "",
    ...partial,
  };
}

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

function makeLog(taskId: string, log: string) {
  return { task_id: taskId, log, truncated: false };
}

function makeSession(
  base: Session,
  id: string,
  title: string,
  parentId: string | null = null,
): Session {
  return { ...base, id, title, parent_id: parentId, archived: false };
}

describe("TasksTab 会话归属、断线与同名/同 ID 隔离", () => {
  let stopBoot: (() => void) | null = null;
  let baseSession: Session;

  beforeEach(async () => {
    useMesh.setState({ panels: {}, mode: "chat", toasts: [] });
    const bridge = createMockBridge();
    stopBoot = startConnection(bridge);
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(0);
    });
    baseSession = useMesh.getState().sessions[0]!;
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("切会话后进程树恢复折叠不扫描，延迟返回的旧任务与旧进程列表不得覆盖新会话", async () => {
    const sessA = makeSession(baseSession, "sess-a", "会话 A");
    const sessB = makeSession(baseSession, "sess-b", "会话 B");
    useMesh.setState({ sessions: [sessA, sessB] });

    const tasksA = deferred<BgTaskInfo[]>();
    const treeA = deferred<SessionProcessEntry[]>();
    const treeB = deferred<SessionProcessEntry[]>();

    const listTasksSpy = vi.spyOn(workspace, "listBgTasks").mockImplementation((sessionId) => {
      if (sessionId === sessA.id) return tasksA.promise;
      return Promise.resolve([makeTask({ id: "bg-b", name: "会话B任务" })]);
    });
    const listTreeSpy = vi
      .spyOn(workspace, "listSessionProcessTree")
      .mockImplementation((sessionId) => {
        if (sessionId === sessA.id) return treeA.promise;
        return treeB.promise;
      });

    const view = render(<TasksTab session={sessA} />);
    expect(listTreeSpy).not.toHaveBeenCalled();

    // 在会话 A 展开进程树，产生在途慢请求
    fireEvent.click(view.getByText("会话进程树"));
    await waitFor(() => expect(listTreeSpy).toHaveBeenCalledWith(sessA.id));

    // 切到会话 B：应恢复折叠，不应自动扫描 B 的进程树
    view.rerender(<TasksTab session={sessB} />);
    await view.findByText("会话B任务");
    expect(listTreeSpy).toHaveBeenCalledTimes(1);
    expect(view.getByRole("button", { name: /会话进程树/ }).getAttribute("aria-expanded")).toBe(
      "false",
    );

    // 展开 B 的进程树并先返回 B 的进程
    fireEvent.click(view.getByText("会话进程树"));
    await waitFor(() => expect(listTreeSpy).toHaveBeenCalledWith(sessB.id));
    await act(async () => {
      treeB.resolve([makeProc(202, "node server-b.js --port 4000")]);
    });
    await view.findByText("node server-b.js --port 4000");

    // 延迟返回 A 的旧任务和旧进程树，均不得覆盖 B
    await act(async () => {
      tasksA.resolve([makeTask({ id: "bg-a", name: "会话A旧任务" })]);
      treeA.resolve([makeProc(101, "python stale-a.py --stale")]);
    });

    expect(view.getByText("会话B任务")).toBeTruthy();
    expect(view.queryByText("会话A旧任务")).toBeNull();
    expect(view.getByText("node server-b.js --port 4000")).toBeTruthy();
    expect(view.queryByText("python stale-a.py --stale")).toBeNull();
    expect(listTasksSpy).toHaveBeenCalledWith(sessB.id);
  });

  it("从父会话切到子会话遇到同 owner+id 任务时，清理展开日志、筛选词和停止二次确认，且保留搜索功能", async () => {
    const parent = makeSession(baseSession, "parent-1", "主会话");
    const child = makeSession(baseSession, "child-1", "子会话", parent.id);
    useMesh.setState({ sessions: [parent, child] });

    const sharedTask = makeTask({ id: "bg-shared", name: "共享子任务" });
    vi.spyOn(workspace, "listBgTasks").mockImplementation((sessionId) => {
      if (sessionId === child.id) return Promise.resolve([sharedTask]);
      return Promise.resolve([]);
    });

    const staleLog = deferred<{ task_id: string; log: string; truncated: boolean }>();
    let logCalls = 0;
    vi.spyOn(workspace, "readBgTaskLog").mockImplementation(() => {
      logCalls += 1;
      if (logCalls === 1) {
        return Promise.resolve({
          task_id: sharedTask.id,
          log: "INFO boot\nERROR old failure",
          truncated: false,
        });
      }
      if (logCalls === 2) return staleLog.promise;
      return Promise.resolve({
        task_id: sharedTask.id,
        log: "step 1 ok\nWARN cache miss\nstep 2 done",
        truncated: false,
      });
    });

    const view = render(<TasksTab session={parent} />);
    await view.findByText("共享子任务");

    // 展开日志并输入筛选词
    fireEvent.click(view.getByText("日志"));
    await view.findByText(/ERROR old failure/);
    const filterInput = view.getByLabelText("筛选后台任务日志");
    fireEvent.change(filterInput, { target: { value: "ERROR" } });
    expect(view.getByText(/匹配 1 \/ 2 行/)).toBeTruthy();

    // 触发一次未决的旧日志刷新，并进入“确认停止”待确认态
    fireEvent.click(view.getByText("刷新"));
    fireEvent.click(view.getByText("停止"));
    expect(view.getByText("确认停止")).toBeTruthy();

    // 切到子会话：即使任务 owner+id 完全一致，也应清理展开日志与二次确认
    view.rerender(<TasksTab session={child} />);
    await view.findByText("共享子任务");
    expect(view.queryByLabelText("筛选后台任务日志")).toBeNull();
    expect(view.queryByText("确认停止")).toBeNull();
    expect(view.getByText("停止")).toBeTruthy();

    // 父会话遗留的慢日志返回不得污染子会话
    await act(async () => {
      staleLog.resolve({
        task_id: sharedTask.id,
        log: "STALE PARENT LOG",
        truncated: false,
      });
    });
    expect(view.queryByText(/STALE PARENT LOG/)).toBeNull();

    // 在子会话重新展开日志：旧筛选词已清空，且原本日志搜索与 Esc 清空正常保留
    fireEvent.click(view.getByText("日志"));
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
    const parent = makeSession(baseSession, "root-s", "主会话");
    const child = makeSession(baseSession, "child-s", "子任务会话", parent.id);
    useMesh.setState({ sessions: [parent, child] });

    const parentTask = makeTask({
      id: "same-id",
      name: "同名构建任务",
      started_at: 2_000,
    });
    const childTask = makeTask({
      id: "same-id",
      name: "同名构建任务",
      started_at: 1_000,
    });

    vi.spyOn(workspace, "listBgTasks").mockImplementation((sessionId) => {
      if (sessionId === parent.id) return Promise.resolve([parentTask]);
      if (sessionId === child.id) return Promise.resolve([childTask]);
      return Promise.resolve([]);
    });

    const childLog = deferred<{ task_id: string; log: string; truncated: boolean }>();
    const parentLog = deferred<{ task_id: string; log: string; truncated: boolean }>();
    vi.spyOn(workspace, "readBgTaskLog").mockImplementation((sessionId, taskId) => {
      expect(taskId).toBe("same-id");
      return sessionId === child.id ? childLog.promise : parentLog.promise;
    });
    const stopSpy = vi.spyOn(workspace, "stopBgTask").mockResolvedValue(undefined);

    const view = render(<TasksTab session={parent} />);
    const parentBadge = await view.findByText("本会话");
    const childBadge = await view.findByText("子任务会话");
    const parentRow = parentBadge.parentElement?.parentElement;
    const childRow = childBadge.parentElement?.parentElement;
    if (!parentRow || !childRow) throw new Error("未找到任务行");

    // 点击子会话行的停止，只有子会话行进入确认态，主会话行保持“停止”
    fireEvent.click(within(childRow).getByText("停止"));
    expect(within(childRow).getByText("确认停止")).toBeTruthy();
    expect(within(parentRow).getByText("停止")).toBeTruthy();
    expect(within(parentRow).queryByText("确认停止")).toBeNull();

    // 确认停止只路由到子会话原始归属
    fireEvent.click(within(childRow).getByText("确认停止"));
    await waitFor(() => expect(stopSpy).toHaveBeenCalledExactlyOnceWith(child.id, "same-id"));

    // 先点开子会话日志（慢），再改点主会话日志（快），最后子会话慢日志到达不得覆盖主会话日志
    fireEvent.click(within(childRow).getByText("日志"));
    fireEvent.click(within(parentRow).getByText("日志"));
    await act(async () => {
      parentLog.resolve({ task_id: "same-id", log: "PARENT LOG CONTENT", truncated: false });
    });
    await within(parentRow).findByText("PARENT LOG CONTENT");

    await act(async () => {
      childLog.resolve({ task_id: "same-id", log: "CHILD LOG CONTENT", truncated: false });
    });
    expect(within(parentRow).getByText("PARENT LOG CONTENT")).toBeTruthy();
    expect(view.queryByText("CHILD LOG CONTENT")).toBeNull();
  });

  it("切会话时正在执行中的停止任务和终止进程完成后，不得把旧会话列表刷回新会话", async () => {
    const sessA = makeSession(baseSession, "act-a", "会话 A");
    const sessB = makeSession(baseSession, "act-b", "会话 B");
    useMesh.setState({ sessions: [sessA, sessB] });

    vi.spyOn(workspace, "listBgTasks").mockImplementation((sessionId) => {
      if (sessionId === sessA.id) {
        return Promise.resolve([makeTask({ id: "t-a", name: "旧会话任务A" })]);
      }
      return Promise.resolve([makeTask({ id: "t-b", name: "新会话任务B" })]);
    });
    vi.spyOn(workspace, "listSessionProcessTree").mockImplementation((sessionId) => {
      if (sessionId === sessA.id) {
        return Promise.resolve([makeProc(501, "python worker-a.py --id 1")]);
      }
      return Promise.resolve([makeProc(602, "node fresh-b.js --port 3000")]);
    });

    const stopPending = deferred<void>();
    const killPending = deferred<void>();
    vi.spyOn(workspace, "stopBgTask").mockReturnValue(stopPending.promise);
    vi.spyOn(workspace, "killSessionProcess").mockReturnValue(killPending.promise);

    const view = render(<TasksTab session={sessA} />);
    await view.findByText("旧会话任务A");
    fireEvent.click(view.getByText("会话进程树"));
    await view.findByText("python worker-a.py --id 1");

    // 发起停止后台任务和终止进程（都在途未完成）
    fireEvent.click(view.getByText("停止"));
    fireEvent.click(view.getByText("确认停止"));
    fireEvent.click(view.getByText("终止"));
    fireEvent.click(view.getByText("确认终止"));

    // 立即切换到会话 B 并展开 B 的进程树
    view.rerender(<TasksTab session={sessB} />);
    await view.findByText("新会话任务B");
    fireEvent.click(view.getByText("会话进程树"));
    await view.findByText("node fresh-b.js --port 3000");

    // 会话 A 的停止/终止请求延迟完成，不得调用旧闭包把 A 的任务/进程刷进 B
    await act(async () => {
      stopPending.resolve(undefined);
      killPending.resolve(undefined);
    });

    await waitFor(() => {
      expect(view.getByText("新会话任务B")).toBeTruthy();
      expect(view.getByText("node fresh-b.js --port 3000")).toBeTruthy();
    });
    expect(view.queryByText("旧会话任务A")).toBeNull();
    expect(view.queryByText("python worker-a.py --id 1")).toBeNull();
  });

  it("断线时清理列表、日志与停止确认并丢弃迟到响应，重连后恢复正常且折叠态不扫描进程树", async () => {
    const sess = makeSession(baseSession, "net-s", "断线会话");
    useMesh.setState({ sessions: [sess] });

    const staleTasks = deferred<BgTaskInfo[]>();
    const staleLog = deferred<{ task_id: string; log: string; truncated: boolean }>();
    const staleTree = deferred<SessionProcessEntry[]>();

    let taskCall = 0;
    vi.spyOn(workspace, "listBgTasks").mockImplementation(() => {
      taskCall += 1;
      if (taskCall === 1) return Promise.resolve([makeTask({ id: "t1", name: "初始任务" })]);
      if (taskCall === 2) return staleTasks.promise;
      return Promise.resolve([makeTask({ id: "t2", name: "重连后新任务" })]);
    });
    let logCall = 0;
    vi.spyOn(workspace, "readBgTaskLog").mockImplementation(() => {
      logCall += 1;
      if (logCall === 1) {
        return Promise.resolve({ task_id: "t1", log: "initial log", truncated: false });
      }
      return staleLog.promise;
    });
    let treeCall = 0;
    const treeSpy = vi.spyOn(workspace, "listSessionProcessTree").mockImplementation(() => {
      treeCall += 1;
      if (treeCall === 1) return Promise.resolve([makeProc(700, "cargo watch --exec check")]);
      return staleTree.promise;
    });

    const connectedState = useMesh.getState().connection;
    const view = render(<TasksTab session={sess} />);
    await view.findByText("初始任务");

    // 展开日志、展开进程树，并进入停止待确认态
    fireEvent.click(view.getByText("日志"));
    await view.findByText("initial log");
    fireEvent.click(view.getByText("会话进程树"));
    await view.findByText("cargo watch --exec check");
    fireEvent.click(view.getByText("停止"));
    expect(view.getByText("确认停止")).toBeTruthy();

    // 触发新一轮刷新产生在途请求（随后立即断线）
    fireEvent.click(view.getByTitle("刷新"));
    fireEvent.click(view.getByText("刷新"));

    act(() => {
      useMesh.setState({ connection: { state: "disconnected" } });
    });

    // 断线后旧列表、日志、进程树展开态与二次确认已清空
    expect(view.queryByText("初始任务")).toBeNull();
    expect(view.queryByText("initial log")).toBeNull();
    expect(view.queryByText("cargo watch --exec check")).toBeNull();
    expect(view.queryByText("确认停止")).toBeNull();
    expect(view.getByRole("button", { name: /会话进程树/ }).getAttribute("aria-expanded")).toBe(
      "false",
    );

    // 断线前的旧请求延迟返回，均不得写入页面
    const treeCallsBeforeReconnect = treeSpy.mock.calls.length;

    await act(async () => {
      staleTasks.resolve([makeTask({ id: "t-stale", name: "断线前迟到任务" })]);
      staleLog.resolve(makeLog("t1", "STALE DISCONNECTED LOG"));
      staleTree.resolve([makeProc(701, "stale-proc --old")]);
    });

    expect(view.queryByText("断线前迟到任务")).toBeNull();
    expect(view.queryByText("STALE DISCONNECTED LOG")).toBeNull();
    expect(view.queryByText("stale-proc --old")).toBeNull();

    // 重连后自动拉取最新任务，且进程树保持折叠不扫描
    act(() => {
      useMesh.setState({ connection: connectedState });
    });
    await view.findByText("重连后新任务");
    expect(view.queryByText("确认停止")).toBeNull();
    expect(treeSpy).toHaveBeenCalledTimes(treeCallsBeforeReconnect);
  });

  it("相同 session.id 切换 Hub 时，重置旧态且旧 Hub 迟到响应与报错不得污染新 Hub", async () => {
    const sess = makeSession(baseSession, "same-sid", "同名会话");
    useMesh.setState({ hubId: "hub-a", sessions: [sess], toasts: [] });

    const staleTasks = deferred<BgTaskInfo[]>();
    const staleLog = deferred<ReturnType<typeof makeLog>>();
    const staleTree = deferred<SessionProcessEntry[]>();

    let taskCall = 0;
    vi.spyOn(workspace, "listBgTasks").mockImplementation(() => {
      taskCall += 1;
      if (taskCall === 1) return Promise.resolve([makeTask({ id: "t1", name: "HubA任务" })]);
      if (taskCall === 2) return staleTasks.promise;
      return Promise.resolve([makeTask({ id: "t1", name: "HubB任务" })]);
    });
    let logCall = 0;
    vi.spyOn(workspace, "readBgTaskLog").mockImplementation(() => {
      logCall += 1;
      return logCall === 1 ? Promise.resolve(makeLog("t1", "hub-a log")) : staleLog.promise;
    });
    let treeCall = 0;
    const treeSpy = vi.spyOn(workspace, "listSessionProcessTree").mockImplementation(() => {
      treeCall += 1;
      if (treeCall === 1) return Promise.resolve([makeProc(901, "node hub-a.js --a")]);
      if (treeCall === 2) return staleTree.promise;
      return Promise.resolve([makeProc(902, "node hub-b.js --b")]);
    });

    const view = render(<TasksTab session={sess} />);
    await view.findByText("HubA任务");

    // 在 Hub A 展开日志与进程树、进入停止确认，并触发新一轮慢请求
    fireEvent.click(view.getByText("日志"));
    await view.findByText("hub-a log");
    fireEvent.click(view.getByText("会话进程树"));
    await view.findByText("node hub-a.js --a");
    fireEvent.click(view.getByText("停止"));
    expect(view.getByText("确认停止")).toBeTruthy();
    fireEvent.click(view.getByTitle("刷新"));
    fireEvent.click(view.getByText("刷新"));

    // 切换到 Hub B（session.id 完全一致）：应天然重建并默认折叠不扫描
    const treeCallsOnHubA = treeSpy.mock.calls.length;
    act(() => {
      useMesh.setState({ hubId: "hub-b" });
    });

    await view.findByText("HubB任务");
    expect(view.queryByText("HubA任务")).toBeNull();
    expect(view.queryByText("hub-a log")).toBeNull();
    expect(view.queryByText("确认停止")).toBeNull();
    expect(treeSpy).toHaveBeenCalledTimes(treeCallsOnHubA);

    // 展开 Hub B 进程树后，让 Hub A 迟到响应（含失败 reject）到达，均不得污染或弹错
    fireEvent.click(view.getByText("会话进程树"));
    await view.findByText("node hub-b.js --b");
    await act(async () => {
      staleTasks.reject(new Error("hub-a timeout"));
      staleLog.resolve(makeLog("t1", "STALE HUB-A LOG"));
      staleTree.resolve([makeProc(903, "python hub-a-stale.py --old")]);
    });

    expect(view.getByText("HubB任务")).toBeTruthy();
    expect(view.getByText("node hub-b.js --b")).toBeTruthy();
    expect(view.queryByText("STALE HUB-A LOG")).toBeNull();
    expect(view.queryByText("python hub-a-stale.py --old")).toBeNull();
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("跨会话遇到相同 PID 或折叠进程树时，进程终止二次确认被清除且不串台", async () => {
    const sessA = makeSession(baseSession, "pid-a", "进程会话 A");
    const sessB = makeSession(baseSession, "pid-b", "进程会话 B");
    useMesh.setState({ sessions: [sessA, sessB] });

    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([]);
    vi.spyOn(workspace, "listSessionProcessTree").mockImplementation((sessionId) =>
      Promise.resolve([
        makeProc(8888, sessionId === sessA.id ? "node worker-a.js --a" : "node worker-b.js --b"),
      ]),
    );
    const killSpy = vi.spyOn(workspace, "killSessionProcess").mockResolvedValue(undefined);

    const view = render(<TasksTab session={sessA} />);
    fireEvent.click(view.getByText("会话进程树"));
    await view.findByText("node worker-a.js --a");
    fireEvent.click(view.getByText("终止"));
    expect(view.getByText("确认终止")).toBeTruthy();

    // 切到会话 B 再展开进程树：即使 PID 相同，也不能直接处于“确认终止”态
    view.rerender(<TasksTab session={sessB} />);
    fireEvent.click(view.getByText("会话进程树"));
    await view.findByText("node worker-b.js --b");
    expect(view.queryByText("确认终止")).toBeNull();
    expect(view.getByText("终止")).toBeTruthy();

    // 在 B 点击一次进入确认态，再折叠进程树并重新展开，确认态应被清空
    fireEvent.click(view.getByText("终止"));
    expect(view.getByText("确认终止")).toBeTruthy();
    fireEvent.click(view.getByText("会话进程树"));
    fireEvent.click(view.getByText("会话进程树"));
    await view.findByText("node worker-b.js --b");
    expect(view.queryByText("确认终止")).toBeNull();
    expect(killSpy).not.toHaveBeenCalled();
  });
});
