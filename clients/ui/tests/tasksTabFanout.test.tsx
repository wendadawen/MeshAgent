// 多子会话任务面板与归档核查有界并发回归：防一次性扇出打穿服务端单连接并发上限。

import { act, cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { makeSession } from "../src/bridge/mockData";
import { RPC_FANOUT_CONCURRENCY } from "../src/state/concurrency";
import { startConnection } from "../src/state/connection";
import { errorText, fail } from "../src/state/errors";
import { useMesh } from "../src/state/store";
import type { EventEnvelope } from "../src/protocol";
import type { BgTaskInfo, Session } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { buildArchivePlan } from "../src/views/sidebar/archiveConfirm";
import { TasksTab } from "../src/views/workspace/TasksTab";

function makeTask(id: string, name: string): BgTaskInfo {
  return {
    id,
    name,
    kind: "command",
    command: `run ${name}`,
    status: "running",
    pid: 2000,
    exit_code: null,
    started_at: 1_700_000_000_000,
    finished_at: null,
    fire_at: null,
  };
}

describe("多子会话并发扇出限流与增量刷新回归", () => {
  let stopBoot: (() => void) | null = null;
  let parent: Session;
  let children: Session[];

  beforeEach(async () => {
    useMesh.setState({ panels: {}, mode: "chat", toasts: [] });
    stopBoot = startConnection(createMockBridge());
    await waitFor(() => {
      expect(useMesh.getState().connection.state).toBe("connected");
      expect(useMesh.getState().sessions.length).toBeGreaterThan(0);
    });
    parent = useMesh.getState().sessions[0]!;
    children = Array.from({ length: 40 }, (_, i) =>
      makeSession({
        id: `child-${i}`,
        title: `子会话 ${i}`,
        provider: "codex",
        model: "gpt-6.3-astra",
        parent_id: parent.id,
      }),
    );
    useMesh.setState((s) => ({ sessions: [parent, ...children, ...s.sessions.slice(1)] }));
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
    stopBoot?.();
    stopBoot = null;
  });

  it("TasksTab 面对 40 个子会话时严格限并发，且 bg_tasks_changed 仅增量刷新变化的那 1 个会话", async () => {
    let active = 0;
    let maxActive = 0;
    let wsListener: ((env: EventEnvelope) => void) | null = null;
    vi.spyOn(workspace, "onWorkspaceEvent").mockImplementation((fn) => {
      wsListener = fn;
      return () => {
        if (wsListener === fn) wsListener = null;
      };
    });

    const spy = vi.spyOn(workspace, "listBgTasks").mockImplementation(async (sid) => {
      active += 1;
      maxActive = Math.max(maxActive, active);
      await Promise.resolve();
      await Promise.resolve();
      active -= 1;
      if (sid === "child-5") return [makeTask("bg-5", "初始子任务")];
      return [];
    });

    const view = render(<TasksTab session={parent} />);
    await view.findByText("初始子任务");
    expect(spy).toHaveBeenCalledTimes(41);
    expect(maxActive).toBeLessThanOrEqual(RPC_FANOUT_CONCURRENCY);

    // 单个子会话状态变更时，只应增量重拉该 1 个 owner，不得全组 41 次重拉。
    spy.mockClear();
    spy.mockResolvedValueOnce([makeTask("bg-5-next", "增量更新后的任务")]);
    act(() => {
      wsListener?.({
        seq: 0,
        ts: 1,
        session_id: "child-5",
        event: { type: "bg_tasks_changed" },
      });
    });
    await view.findByText("增量更新后的任务");
    expect(spy).toHaveBeenCalledTimes(1);
    expect(spy).toHaveBeenCalledWith("child-5");
  });

  it("批量失败去重不刷屏，且 rate_limited 不再误报为会话正在生成", async () => {
    expect(errorText(fail("rate_limited", "在途并发请求过多，请稍后重试"))).toBe(
      "请求过于频繁，请稍后重试",
    );
    vi.spyOn(workspace, "listBgTasks").mockRejectedValue(
      fail("rate_limited", "在途并发请求过多，请稍后重试"),
    );

    render(<TasksTab session={parent} />);
    await waitFor(() => {
      expect(useMesh.getState().toasts.length).toBe(1);
    });
    expect(useMesh.getState().toasts[0]?.text).toBe("请求过于频繁，请稍后重试");
  });

  it("buildArchivePlan 核查 40 个子会话后台任务时同样受有界并发约束", async () => {
    let active = 0;
    let maxActive = 0;
    const spy = vi.spyOn(workspace, "listBgTasks").mockImplementation(async (sid) => {
      active += 1;
      maxActive = Math.max(maxActive, active);
      await Promise.resolve();
      active -= 1;
      return sid === "child-12" ? [makeTask("bg-12", "归档前活跃任务")] : [];
    });

    const plan = await buildArchivePlan([parent], parent.title);
    expect(spy).toHaveBeenCalledTimes(41);
    expect(maxActive).toBeLessThanOrEqual(RPC_FANOUT_CONCURRENCY);
    expect(plan?.reasons).toContain("1 个运行中的后台命令");
  });
});
