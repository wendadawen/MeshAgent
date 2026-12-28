import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { useMesh } from "../src/state/store";
import type { BgTaskInfo } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { TaskLog } from "../src/views/workspace/TaskLog";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { Workspace } from "../src/views/workspace/Workspace";
import { testConnectedState } from "./fixtures/bridge";
import { resetMeshState } from "./fixtures/domain";

function testSession(overrides?: { id?: string; parent_id?: string }) {
  const id = overrides?.id ?? "s1";
  return makeSession({
    id,
    title: id,
    provider: "mock",
    model: "mock-1",
    cwd: "/repo",
    ...(overrides?.parent_id ? { parent_id: overrides.parent_id } : {}),
  });
}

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
  vi.restoreAllMocks();
});

describe("workspace 任务、外壳与输入法修复回归 (fix2)", () => {
  it("V50-208: TasksTab CSS 使用 -fg 状态令牌并保持任务行单行紧凑不强制折行", () => {
    const css = readFileSync(
      resolve(__dirname, "../src/views/workspace/TasksTab.module.css"),
      "utf8",
    );
    expect(css).toContain("background: var(--color-warn-fg);");
    expect(css).toContain("color: var(--color-err-fg);");
    expect(css).not.toContain("@media (max-width: 480px)");
  });

  it("V50-704: 多子会话同时刷新失败（不同 detail）仅聚合弹 1 条 Error Toast", async () => {
    const parent = testSession({ id: "parent" });
    const child1 = testSession({ id: "child-1", parent_id: "parent" });
    const child2 = testSession({ id: "child-2", parent_id: "parent" });
    useMesh.setState({ sessions: [parent, child1, child2] });

    vi.spyOn(workspace, "listBgTasks").mockImplementation(async (sid) => {
      throw { code: "unknown", detail: `failed-${sid}` };
    });

    render(<TasksTab session={parent} />);
    await waitFor(() => {
      expect(useMesh.getState().toasts.length).toBe(1);
    });
    expect(useMesh.getState().toasts[0]?.detail).toContain("3 个会话任务刷新失败");
  });

  it("V50-917: 手动折叠历史任务后，新任务归入历史不强制重新展开", async () => {
    const s1 = testSession({ id: "s1" });
    useMesh.setState({ sessions: [s1] });
    const listSpy = vi
      .spyOn(workspace, "listBgTasks")
      .mockResolvedValueOnce([makeTask("t1", "completed"), makeTask("t2", "running")]);
    vi.spyOn(workspace, "readBgTaskLog").mockResolvedValue({
      task_id: "t1",
      log: "ok",
      truncated: false,
    });

    render(<TasksTab session={s1} />);
    const histToggle = await screen.findByRole("button", { name: /历史任务/ });
    fireEvent.click(histToggle);
    expect(await screen.findByText("task-t1")).toBeTruthy();

    // 展开 t1 日志后手动折叠历史卡
    const logBtns = screen.getAllByRole("button", { name: "日志" });
    fireEvent.click(logBtns[1]!);
    fireEvent.click(histToggle);
    expect(histToggle.getAttribute("aria-expanded")).toBe("false");

    // 刷新让 t2 也归入历史，历史卡应保持折叠
    listSpy.mockResolvedValueOnce([makeTask("t1", "completed"), makeTask("t2", "completed")]);
    fireEvent.click(screen.getByTitle("刷新"));
    await waitFor(() => expect(listSpy).toHaveBeenCalledTimes(2));
    expect(screen.getByRole("button", { name: /历史任务/ }).getAttribute("aria-expanded")).toBe(
      "false",
    );
  });

  it("V50-912/V50-707: TaskLog 已有日志后后续刷新失败仍内联报错，且不重复弹 Toast", async () => {
    const readSpy = vi
      .spyOn(workspace, "readBgTaskLog")
      .mockResolvedValueOnce({ task_id: "t1", log: "line 1", truncated: false })
      .mockRejectedValueOnce({ code: "io_error", detail: "disk offline" });

    render(<TaskLog task={{ ...makeTask("t1", "completed"), owner: "s1" }} />);
    await screen.findByText("line 1");

    const toastsBefore = useMesh.getState().toasts.length;
    fireEvent.click(screen.getByRole("button", { name: "刷新" }));
    await waitFor(() => expect(readSpy).toHaveBeenCalledTimes(2));
    expect(await screen.findByRole("alert")).toBeTruthy();
    expect(screen.getByText(/disk offline/)).toBeTruthy();
    expect(useMesh.getState().toasts.length).toBe(toastsBefore);
  });

  it("V50-722: 固定标签具 tablist/tab 语义", async () => {
    const s1 = testSession({ id: "s1" });
    useMesh.setState({
      mode: "chat",
      sessions: [s1],
      activeId: "s1",
      panels: {
        s1: {
          open: true,
          tab: "files",
        },
      },
    });
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });

    const { container } = render(<Workspace narrow={false} />);

    // V50-722: 固定标签具备 tablist / tab / aria-selected（含移动端远程网页查看标签）
    const tablist = screen.getByRole("tablist", { name: "工作区标签页" });
    const tabs = tablist.querySelectorAll('[role="tab"]');
    expect(tabs.length).toBe(4);
    expect(tabs[0]?.getAttribute("aria-selected")).toBe("true");
    expect(container.querySelector('[class*="tabStrip"]')?.contains(tablist)).toBe(true);
  });
});
