import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import {
  act,
  cleanup,
  fireEvent,
  render,
  renderHook,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import { useMesh } from "../src/state/store";
import type { BgTaskInfo } from "../src/state/types";
import * as workspace from "../src/state/workspace";
import { TaskLog } from "../src/views/workspace/TaskLog";
import { TasksTab } from "../src/views/workspace/TasksTab";
import { Workspace } from "../src/views/workspace/Workspace";
import { useStageIme } from "../src/views/workspace/useStageIme";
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
  it("V50-208/V50-451: TasksTab CSS 使用 -fg 状态令牌并在 480px 以下允许任务行折行", () => {
    const css = readFileSync(
      resolve(__dirname, "../src/views/workspace/TasksTab.module.css"),
      "utf8",
    );
    expect(css).toContain("background: var(--color-warn-fg);");
    expect(css).toContain("color: var(--color-err-fg);");
    expect(css).toContain("@media (max-width: 480px)");
    expect(css).toContain("flex-wrap: wrap;");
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

  it("V50-452/V50-722/V50-706/V50-460: 固定标签具 tablist/tab 语义、addTabWrap 在滚动区外、forbidden 不重试、WebTab 切换保活", async () => {
    const s1 = testSession({ id: "s1" });
    useMesh.setState({
      mode: "chat",
      sessions: [s1],
      activeId: "s1",
      panels: {
        s1: {
          open: true,
          tab: "files",
          tabs: [
            {
              id: "web-1",
              title: "Tab 1",
              cdpPort: 9222,
              cdpTarget: {
                id: "t1",
                title: "Tab 1",
                url: "http://example.com",
                ws_url: "ws://127.0.0.1:9222/t1",
              },
            },
          ],
        },
      },
    });
    vi.spyOn(workspace, "listWorkspaceFiles").mockResolvedValue({ path: "", entries: [] });
    vi.spyOn(workspace, "getWebBrowserStatus").mockResolvedValue({
      port: 9222,
      targets: [
        {
          id: "t1",
          title: "Tab 1",
          url: "http://example.com",
          ws_url: "ws://127.0.0.1:9222/t1",
        },
      ],
    });
    vi.spyOn(workspace, "listCdpTargets").mockResolvedValue([
      {
        id: "t1",
        title: "Tab 1",
        url: "http://example.com",
        ws_url: "ws://127.0.0.1:9222/t1",
      },
    ]);
    const ensureSpy = vi.spyOn(workspace, "ensureWebBrowser");
    const createSpy = vi
      .spyOn(workspace, "createWebTab")
      .mockRejectedValueOnce({ code: "forbidden", detail: "no permission" });

    const { container } = render(<Workspace narrow={false} />);

    // V50-722: 固定标签具备 tablist / tab / aria-selected
    const tablist = screen.getByRole("tablist", { name: "工作区标签页" });
    const tabs = tablist.querySelectorAll('[role="tab"]');
    expect(tabs.length).toBe(3);
    expect(tabs[0]?.getAttribute("aria-selected")).toBe("true");

    // V50-452: addTabWrap 与 fixedTabs 均在 tabStrip 横滚容器之外
    const strip = container.querySelector('[class*="tabStrip"]');
    const addBtn = screen.getByLabelText("新建网页标签");
    expect(strip?.contains(tablist)).toBe(false);
    expect(strip?.contains(addBtn)).toBe(false);

    // V50-706: 新建网页遇 forbidden 不得调用 ensureWebBrowser 重试
    fireEvent.click(addBtn);
    await waitFor(() => expect(createSpy).toHaveBeenCalledTimes(1));
    expect(ensureSpy).not.toHaveBeenCalled();

    // V50-460: WebTab 保持挂载（切回 files 时仅 hidden）
    expect(
      container.querySelector(
        'input[type="url"], input[aria-label*="网址"], input[placeholder*="网址"]',
      ),
    ).toBeTruthy();
  });

  it("V50-593: useStageIme 在 IME 组词期间忽略 onPaste 派发", () => {
    const sendInput = vi.fn().mockResolvedValue(undefined);
    const attachedTabRef = { current: "tab-1" };
    const { result } = renderHook(() => useStageIme({ attachedTabRef, sendInput }));

    act(() => {
      result.current.imeHandlers.onCompositionStart();
      result.current.imeHandlers.onPaste({
        clipboardData: { getData: () => "pasted" },
        preventDefault: vi.fn(),
      } as unknown as React.ClipboardEvent<HTMLInputElement>);
    });
    expect(sendInput).not.toHaveBeenCalled();

    act(() => {
      result.current.imeHandlers.onCompositionEnd({
        currentTarget: { value: "" },
      } as unknown as React.CompositionEvent<HTMLInputElement>);
      result.current.imeHandlers.onPaste({
        clipboardData: { getData: () => "pasted" },
        preventDefault: vi.fn(),
      } as unknown as React.ClipboardEvent<HTMLInputElement>);
    });
    expect(sendInput).toHaveBeenCalledWith("tab-1", { kind: "text", text: "pasted" });
  });
});
