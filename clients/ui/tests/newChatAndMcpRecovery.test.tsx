// 新建对话目录校验与 MCP 重连同步回归测试：覆盖瞬时错误重试、快捷目录切换保护、
// McpPage mcpsSyncedRev 同步解锁与退避恢复，以及日志弹窗/通知页/顶栏标题边界保护。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import * as actions from "../src/state/actions";
import * as connection from "../src/state/connection";
import * as errors from "../src/state/errors";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import * as workspace from "../src/state/workspace";
import { NewChat } from "../src/views/chat/NewChat";
import { TopBar } from "../src/views/chat/TopBar";
import { NotifyPage } from "../src/views/settings/LinkPages";
import { McpPage } from "../src/views/settings/McpPage";
import { ServerLogModal } from "../src/views/settings/ServerLogModal";
import { testCaps, testConnectedState, testHub } from "./fixtures/bridge";
import { deferred, resetMeshState, testSession } from "./fixtures/domain";

beforeEach(() => {
  vi.spyOn(connection, "capabilities").mockReturnValue(testCaps({ platform: "macos" }));
  resetMeshState({
    hubId: "h1",
    hubName: "Hub 1",
    hubs: [testHub("h1", "Hub 1"), testHub("h2", "Hub 2")],
    connection: testConnectedState("h1", "Hub 1"),
    providers: PROVIDERS,
    mcpsSyncedRev: 0,
    externalMcps: [],
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("NewChat 目录校验与快捷切换保护", () => {
  it("静默重连期间未校验完的 initial 目录不视作无项目，瞬时错误保留原目录待重连自动重试", async () => {
    const listSpy = vi
      .spyOn(hubActions, "listDirs")
      .mockRejectedValueOnce({ code: "timeout", detail: "网络超时" })
      .mockResolvedValueOnce({
        type: "dirs",
        current: "/repo/A",
        parent: "/repo",
        entries: [],
      });
    useMesh.setState({
      connection: { state: "reconnecting", attempt: 1 },
      reconnectGrace: { via: "lan", meta: "局域网" },
      newChat: { key: "new-chat", id: "nc-1", dir: "/repo/A", noDir: false },
    });
    render(
      <NewChat
        draft={{ key: "new-chat", id: "nc-1", dir: "/repo/A", noDir: false }}
        narrow={false}
        collapsed={false}
        onExpand={vi.fn()}
      />,
    );
    expect(screen.queryByText("未挂载项目")).toBeNull();
    expect(screen.getByText("A")).toBeTruthy();
    expect((screen.getByTitle("发送") as HTMLButtonElement).disabled).toBe(true);

    act(() => {
      useMesh.setState({ connection: testConnectedState("h1", "Hub 1") });
    });
    await waitFor(() => expect(listSpy).toHaveBeenCalledTimes(1));
    expect(useMesh.getState().newChat?.noDir).toBe(false);
    expect(useMesh.getState().newChat?.dir).toBe("/repo/A");

    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    act(() => {
      useMesh.setState({ connection: testConnectedState("h1", "Hub 1") });
    });
    await waitFor(() => expect(listSpy).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.getByText("/repo/A")).toBeTruthy());
  });

  it("快捷目录切换失败保留原项目 A，点击「无项目」同步清空 pickerInitial", async () => {
    const sA = testSession({ id: "sa", title: "项目A", cwd: "/repo/A" });
    const sB = testSession({ id: "sb", title: "项目B", cwd: "/repo/B" });
    const listSpy = vi.spyOn(hubActions, "listDirs").mockImplementation(async (p) => {
      if (p === "/repo/B") throw { code: "path_not_found", detail: "不存在" };
      return { type: "dirs", current: p ?? "/repo/A", parent: "/repo", entries: [] };
    });
    useMesh.setState({
      sessions: [sA, sB],
      newChat: { key: "new-chat", id: "nc-2", dir: "/repo/A", noDir: false },
    });

    render(
      <NewChat
        draft={{ key: "new-chat", id: "nc-2", dir: "/repo/A", noDir: false }}
        narrow={false}
        collapsed={false}
        onExpand={vi.fn()}
      />,
    );
    await waitFor(() => expect(screen.getByText("/repo/A")).toBeTruthy());

    fireEvent.click(screen.getByRole("button", { name: "B" }));
    await screen.findByRole("dialog", { name: "选择项目目录" });
    fireEvent.click(screen.getByRole("button", { name: "关闭" }));
    expect(useMesh.getState().newChat?.dir).toBe("/repo/A");
    expect(useMesh.getState().newChat?.noDir).toBe(false);

    listSpy.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "无项目" }));
    expect(useMesh.getState().newChat).toMatchObject({ dir: null, noDir: true });
    fireEvent.click(screen.getByTitle("选择项目目录"));
    await waitFor(() => expect(listSpy).toHaveBeenCalledWith(null));
  });

  it("初始校验未完成前打开目录弹窗并取消，自动恢复校验而非永久锁死发送按钮", async () => {
    const first = deferred<{ type: "dirs"; current: string; parent: string | null; entries: [] }>();
    const listSpy = vi
      .spyOn(hubActions, "listDirs")
      .mockImplementationOnce(() => first.promise)
      .mockResolvedValue({
        type: "dirs",
        current: "/repo/A",
        parent: "/repo",
        entries: [],
      });
    useMesh.setState({ newChat: { key: "new-chat", id: "nc-a", dir: "/repo/A", noDir: false } });

    render(
      <NewChat
        draft={{ key: "new-chat", id: "nc-a", dir: "/repo/A", noDir: false }}
        narrow={false}
        collapsed={false}
        onExpand={vi.fn()}
      />,
    );
    expect((screen.getByTitle("发送") as HTMLButtonElement).disabled).toBe(true);

    fireEvent.click(screen.getByRole("button", { name: /A/ }));
    await screen.findByRole("dialog", { name: "选择项目目录" });
    fireEvent.click(screen.getByRole("button", { name: "关闭" }));

    await waitFor(() => expect(screen.getByText("/repo/A")).toBeTruthy());
    expect(listSpy.mock.calls.filter(([p]) => p === "/repo/A").length).toBeGreaterThanOrEqual(2);
    expect(useMesh.getState().newChat?.dir).toBe("/repo/A");
    expect(useMesh.getState().newChat?.noDir).toBe(false);
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "hi" } });
    expect((screen.getByTitle("发送") as HTMLButtonElement).disabled).toBe(false);
  });

  it("初始校验完成前点最近项目芯片失败或关闭弹窗，自动恢复校验初始目录", async () => {
    const first = deferred<{ type: "dirs"; current: string; parent: string | null; entries: [] }>();
    const sB = testSession({ id: "sb", title: "项目B", cwd: "/repo/B" });
    const listSpy = vi.spyOn(hubActions, "listDirs").mockImplementation((p) => {
      if (p === "/repo/B") return Promise.reject({ code: "path_not_found", detail: "不存在" });
      if (listSpy.mock.calls.length === 1) return first.promise;
      return Promise.resolve({
        type: "dirs",
        current: p ?? "/repo/A",
        parent: "/repo",
        entries: [],
      });
    });
    useMesh.setState({
      sessions: [sB],
      newChat: { key: "new-chat", id: "nc-b", dir: "/repo/A", noDir: false },
    });

    render(
      <NewChat
        draft={{ key: "new-chat", id: "nc-b", dir: "/repo/A", noDir: false }}
        narrow={false}
        collapsed={false}
        onExpand={vi.fn()}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "B" }));
    await screen.findByRole("dialog", { name: "选择项目目录" });
    fireEvent.click(screen.getByRole("button", { name: "关闭" }));

    await waitFor(() => expect(screen.getByText("/repo/A")).toBeTruthy());
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "hello" } });
    expect((screen.getByTitle("发送") as HTMLButtonElement).disabled).toBe(false);
  });

  it("连接正常时遇瞬时 timeout 最多退避重试 2 次，耗尽后展示重试校验按钮且不误建无项目会话", async () => {
    vi.useFakeTimers();
    const listSpy = vi
      .spyOn(hubActions, "listDirs")
      .mockRejectedValueOnce({ code: "timeout", detail: "网络超时" })
      .mockRejectedValueOnce({ code: "timeout", detail: "网络超时" })
      .mockRejectedValueOnce({ code: "timeout", detail: "网络超时" })
      .mockResolvedValueOnce({
        type: "dirs",
        current: "/repo/A",
        parent: "/repo",
        entries: [],
      });
    useMesh.setState({ newChat: { key: "new-chat", id: "nc-c", dir: "/repo/A", noDir: false } });

    render(
      <NewChat
        draft={{ key: "new-chat", id: "nc-c", dir: "/repo/A", noDir: false }}
        narrow={false}
        collapsed={false}
        onExpand={vi.fn()}
      />,
    );
    await act(async () => {
      await Promise.resolve();
    });
    expect(listSpy).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1200);
    });
    expect(listSpy).toHaveBeenCalledTimes(2);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    expect(listSpy).toHaveBeenCalledTimes(3);
    expect(useMesh.getState().newChat?.noDir).toBe(false);
    expect(useMesh.getState().newChat?.dir).toBe("/repo/A");
    expect(screen.queryByText("正在校验项目目录…")).toBeNull();
    expect(screen.getByText(/无法校验「A」/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "重试校验" })).toBeTruthy();
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "hi" } });
    expect((screen.getByTitle("发送") as HTMLButtonElement).disabled).toBe(true);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "重试校验" }));
      await Promise.resolve();
    });
    expect(listSpy).toHaveBeenCalledTimes(4);
    expect(screen.getByText("/repo/A")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "重试校验" })).toBeNull();
    expect((screen.getByTitle("发送") as HTMLButtonElement).disabled).toBe(false);
  });
});

describe("McpPage mcpsSyncedRev 驱动解除 awaitingReload 与失败退避恢复", () => {
  it("并发 refreshHub 抢先推进 mcpsSyncedRev 时，即使主动拉取返 false 也立即解除 awaitingReload", async () => {
    const loadSpy = vi
      .spyOn(hubActions, "loadExternalMcps")
      .mockResolvedValueOnce(true)
      .mockResolvedValueOnce(false);
    useMesh.setState({
      hubId: "h1",
      mcpsSyncedRev: 3,
      externalMcps: [{ name: "srv", command: "node", args: ["a.js"], env: [] }],
    });

    render(<McpPage />);
    fireEvent.click(screen.getByRole("button", { name: "编辑" }));
    expect(screen.getByText("编辑「srv」")).toBeTruthy();

    act(() => {
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 1 },
        reconnectGrace: { via: "lan", meta: "局域网" },
        externalMcps: [],
      });
    });
    await act(async () => {
      useMesh.setState({ connection: testConnectedState("h1", "Hub 1"), externalMcps: [] });
      await Promise.resolve();
    });
    expect(loadSpy).toHaveBeenCalledTimes(2);
    expect(screen.getByText("编辑「srv」")).toBeTruthy();

    act(() => {
      useMesh.setState({ mcpsSyncedRev: 4, externalMcps: [] });
    });
    await waitFor(() => expect(screen.getByText("添加外部 MCP")).toBeTruthy());
    expect(screen.getByRole("alert").textContent).toContain("已被移除");
  });

  it("重连拉取单次失败经退避自动恢复；全部失败展示重试入口并阻止未同步改名误删旧名", async () => {
    vi.useFakeTimers();
    const saveSpy = vi.spyOn(hubActions, "saveExternalMcp").mockResolvedValue(true);
    const delSpy = vi.spyOn(hubActions, "deleteExternalMcp").mockResolvedValue(true);
    const loadSpy = vi
      .spyOn(hubActions, "loadExternalMcps")
      .mockResolvedValueOnce(true)
      .mockResolvedValueOnce(false)
      .mockResolvedValueOnce(true)
      .mockResolvedValueOnce(false)
      .mockResolvedValueOnce(false)
      .mockResolvedValueOnce(false)
      .mockResolvedValueOnce(true);

    useMesh.setState({
      hubId: "h1",
      mcpsSyncedRev: 1,
      externalMcps: [{ name: "srv", command: "node", args: ["a.js"], env: [] }],
    });
    render(<McpPage />);
    fireEvent.click(screen.getByRole("button", { name: "编辑" }));

    act(() => {
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 1 },
        reconnectGrace: { via: "lan", meta: "局域网" },
        externalMcps: [],
      });
    });
    await act(async () => {
      useMesh.setState({ connection: testConnectedState("h1", "Hub 1"), externalMcps: [] });
      await Promise.resolve();
    });
    expect(screen.getByText("编辑「srv」")).toBeTruthy();

    await act(async () => {
      useMesh.setState({
        externalMcps: [{ name: "srv", command: "node", args: ["a.js"], env: [] }],
      });
      await vi.advanceTimersByTimeAsync(1500);
    });
    expect(loadSpy).toHaveBeenCalledTimes(3);
    expect(screen.queryByRole("button", { name: "重试同步" })).toBeNull();

    act(() => {
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 1 },
        reconnectGrace: { via: "lan", meta: "局域网" },
        externalMcps: [],
      });
    });
    await act(async () => {
      useMesh.setState({ connection: testConnectedState("h1", "Hub 1"), externalMcps: [] });
      await Promise.resolve();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1500);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(4000);
    });
    expect(screen.getByRole("button", { name: "重试同步" })).toBeTruthy();
    expect(screen.getByRole("alert").textContent).toContain("同步失败");

    fireEvent.change(screen.getByPlaceholderText("名称"), { target: { value: "srv-renamed" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(saveSpy).not.toHaveBeenCalled();
    expect(delSpy).not.toHaveBeenCalled();
    expect(screen.getByText(/尚未同步完成/)).toBeTruthy();

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "重试同步" }));
      await Promise.resolve();
    });
    expect(screen.queryByRole("button", { name: "重试同步" })).toBeNull();
    expect(screen.getByText("添加外部 MCP")).toBeTruthy();
  });
});

describe("ServerLogModal / NotifyPage / TopBar 边界保护", () => {
  it("ServerLogModal 拉取失败展示错误态与重试按钮，字节截断文案准确", async () => {
    vi.spyOn(errors, "reportError").mockImplementation(() => {});
    const readSpy = vi
      .spyOn(workspace, "readServerLog")
      .mockRejectedValueOnce(new Error("permission denied"))
      .mockResolvedValueOnce({
        path: "/tmp/hub.log",
        content: "tail line",
        truncated: true,
        size_bytes: 2048,
      });

    render(<ServerLogModal logPath="/tmp/hub.log" canOpenLocal={false} onClose={vi.fn()} />);
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("读取日志失败"));
    expect(screen.queryByText("暂无日志")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    await waitFor(() => expect(readSpy).toHaveBeenCalledTimes(2));
    expect(await screen.findByText(/已截断，仅显示末尾片段/)).toBeTruthy();
    expect(screen.queryByText(/500 行/)).toBeNull();
  });

  it("NotifyPage Android 电池优化跳转抛错时经 reportError 明确提示", async () => {
    const reportSpy = vi.spyOn(errors, "reportError").mockImplementation(() => {});
    vi.spyOn(connection, "capabilities").mockReturnValue(
      testCaps({
        platform: "android",
        hasHardwareKeyboard: false,
        canManageBatteryOptimization: true,
      }),
    );
    vi.spyOn(connection, "isIgnoringBatteryOptimizations").mockResolvedValue(false);
    vi.spyOn(connection, "requestIgnoreBatteryOptimizations").mockRejectedValue(
      new Error("activity missing"),
    );

    render(<NotifyPage />);
    const goBtn = await screen.findByRole("button", { name: "去设置" });
    fireEvent.click(goBtn);
    await waitFor(() => expect(reportSpy).toHaveBeenCalledTimes(1));
  });

  it("TopBar 展示转义 BiDi 控制符但编辑原始标题，且切 Hub 失焦不跨 Hub 误改名", () => {
    const renameSpy = vi.spyOn(actions, "rename").mockResolvedValue(undefined);
    const rawTitle = "abc\u202Edef";
    const s1 = testSession({ id: "s-bidi", title: rawTitle });
    useMesh.setState({ hubId: "h1", sessions: [s1], activeId: s1.id });

    render(<TopBar session={s1} narrow={false} collapsed={false} onExpand={vi.fn()} />);
    const displayEl = screen.getByRole("button", { name: "abc[U+202E]def" });
    fireEvent.click(displayEl);
    const input = screen.getByDisplayValue(rawTitle) as HTMLInputElement;
    fireEvent.change(input, { target: { value: "new\u202Ename" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(renameSpy).toHaveBeenCalledWith("s-bidi", "new\u202Ename");

    renameSpy.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "abc[U+202E]def" }));
    const input2 = screen.getByDisplayValue(rawTitle);
    fireEvent.change(input2, { target: { value: "stale rename" } });
    act(() => {
      useMesh.setState({ hubId: "h2", connection: testConnectedState("h2", "Hub 2") });
    });
    fireEvent.blur(input2);
    expect(renameSpy).not.toHaveBeenCalled();
  });
});
