// TasksTab 运行中后台任务日志定时轮询与停止清理回归测试。

import { act, cleanup, fireEvent, render, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { useMesh } from "../src/state/store";
import type { BgTaskInfo, Session } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { emitWorkspaceEvent } from "../src/state/workspaceEvents";
import { TasksTab } from "../src/views/workspace/TasksTab";

const CONNECTED_STATE = {
  state: "connected" as const,
  server: {
    node_id: "hub-poll",
    name: "测试 Hub",
    version: "0.7.4",
    platform: "macos",
    data_dir: "/tmp",
    log_path: "/tmp/hub.log",
  },
  latestSeq: 1,
  latencyMs: 5,
  via: "lan" as const,
  link: null,
};

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

function makeTask(partial: Partial<BgTaskInfo> & { id: string; name: string }): BgTaskInfo {
  return {
    kind: "command",
    command: `run ${partial.name}`,
    status: "running",
    pid: 2048,
    exit_code: null,
    started_at: 1_700_000_000_000,
    finished_at: null,
    fire_at: null,
    ...partial,
  };
}

const makeLog = (task_id: string, log: string) => ({ task_id, log, truncated: false });

async function flushMicrotasks() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("TasksTab 运行中任务日志轮询与清理", () => {
  let session: Session;

  beforeEach(() => {
    vi.useFakeTimers();
    session = makeSession({
      id: "sess-poll",
      title: "日志轮询会话",
      provider: "codex",
      model: "gpt-5.6-sol",
    });
    useMesh.setState({
      hubId: "hub-poll",
      connection: CONNECTED_STATE,
      sessions: [session],
      panels: {},
      mode: "chat",
      toasts: [],
    });
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("首次日志未返回时列表刷新，尾随读取完成后释放刷新按钮", async () => {
    const first = deferred<ReturnType<typeof makeLog>>();
    vi.spyOn(workspace, "listBgTasks").mockResolvedValue([makeTask({ id: "a", name: "任务" })]);
    const read = vi
      .spyOn(workspace, "readBgTaskLog")
      .mockReturnValueOnce(first.promise)
      .mockResolvedValue(makeLog("a", "最新输出"));
    const view = render(<TasksTab session={session} />);
    await flushMicrotasks();
    fireEvent.click(view.getByText("日志"));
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
    expect(view.getByText("刷新")).toHaveProperty("disabled", false);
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

    // 展开日志立即触发首次拉取
    fireEvent.click(view.getByText("日志"));
    await flushMicrotasks();
    expect(readLogSpy).toHaveBeenCalledTimes(1);
    expect(view.getByText("step 1")).toBeTruthy();

    // 每 2 秒静默轮询一次并更新日志内容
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

    // 任务状态变为已完成并收到 bg_tasks_changed：补拉一次终态日志，随后停止轮询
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
    expect(view.getByText("已完成")).toBeTruthy();

    // 后续推进时间不再触发任何轮询请求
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

    const runRow = view.getByText("运行任务").closest("div")?.parentElement;
    const doneRow = view.getByText("完成任务").closest("div")?.parentElement;
    if (!runRow || !doneRow) throw new Error("未找到任务行");

    // 展开运行任务日志并轮询一次，然后收起日志 -> 后续不再轮询
    fireEvent.click(within(runRow).getByText("日志"));
    await flushMicrotasks();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(2);
    expect(view.getByText(/poll-1/)).toBeTruthy();

    fireEvent.click(within(runRow).getByText("收起"));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(6000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(2);

    // 切换到已完成任务：仅拉取一次，不启动轮询
    fireEvent.click(within(doneRow).getByText("日志"));
    await flushMicrotasks();
    expect(readLogSpy).toHaveBeenCalledTimes(3);
    expect(view.getByText("done-log")).toBeTruthy();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(6000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(3);

    // 重新切回运行任务，模拟一次慢轮询在途期间不重叠重入，且卸载后彻底停止
    fireEvent.click(within(runRow).getByText("日志"));
    await flushMicrotasks();
    expect(readLogSpy).toHaveBeenCalledTimes(4);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(readLogSpy).toHaveBeenCalledTimes(5);

    // 慢轮询未返回时继续推进时间，不并发发起下一次轮询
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
