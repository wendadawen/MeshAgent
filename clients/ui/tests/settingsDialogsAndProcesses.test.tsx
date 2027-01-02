// 弹窗与设置页修复专项单测：DirPicker 断线自动恢复与重试、AddHubDialog 防重入、AgentDetail 就绪门控与切 Hub 清草稿、NetworkPage 脱敏清草稿、MorePages parseShellArgs 与保存锁、ServerLogModal 与 ProcessCard。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession } from "../src/bridge/mockData";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import * as ui from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { DirPicker } from "../src/views/dialogs/DirPicker";
import { HubServicePage } from "../src/views/settings/HubPages";
import { HubsPage } from "../src/views/settings/LinkPages";
import { formatShellArgs, parseShellArgs } from "../src/views/settings/mcpArgs";
import { testConnectedState, testServerInfo } from "./fixtures/bridge";
import { ProcessCard } from "../src/views/settings/ProcessCard";
import { deferred } from "./fixtures/domain";

const makeConnected = (hubId: string) =>
  testConnectedState(hubId, `Hub ${hubId}`, {
    server: testServerInfo(hubId, `Hub ${hubId}`, {
      version: "0.7.2",
      data_dir: "/tmp",
      log_path: "/tmp/hub.log",
    }),
    latencyMs: 5,
  });

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("P1-D7a & P1-D7b: DirPicker 断线等待重连与 AddHubDialog 防重入", () => {
  it("DirPicker 离线时暂缓请求并展示等待连接，连上后自动加载且报错支持手动重试", async () => {
    useMesh.setState({
      hubId: "h1",
      connection: { state: "disconnected", reason: null },
      sessions: [],
    });
    const listSpy = vi
      .spyOn(hubActions, "listDirs")
      .mockRejectedValueOnce({ code: "timeout", detail: "" })
      .mockResolvedValueOnce({
        type: "dirs",
        current: "/Users/me",
        parent: "/Users",
        entries: [{ name: "Projects", path: "/Users/me/Projects" }],
      });

    render(<DirPicker initial={null} selected={null} onChange={() => {}} />);
    expect(screen.getByText(/等待连接 Hub/)).toBeTruthy();
    expect(listSpy).not.toHaveBeenCalled();

    // Hub 连接后自动发起加载（首次模拟超时报错）
    act(() => {
      useMesh.setState({ connection: makeConnected("h1") });
    });
    await screen.findByText("请求超时");
    expect(listSpy).toHaveBeenCalledTimes(1);

    // 点击重试按钮后加载成功
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    await screen.findByText("Projects");
    expect(listSpy).toHaveBeenCalledTimes(2);
  });

  it("DirPicker 切目录途中遇断线时记住目标目录，重连后自动补拉并选中", async () => {
    const navGate = deferred<hubActions.DirListing>();
    const listSpy = vi
      .spyOn(hubActions, "listDirs")
      .mockResolvedValueOnce({
        type: "dirs",
        current: "/Users/me",
        parent: "/Users",
        entries: [{ name: "Projects", path: "/Users/me/Projects" }],
      })
      .mockImplementationOnce(() => navGate.promise)
      .mockResolvedValueOnce({
        type: "dirs",
        current: "/Users/me/Projects",
        parent: "/Users/me",
        entries: [],
      });
    const onChange = vi.fn();
    useMesh.setState({ hubId: "h1", connection: makeConnected("h1"), sessions: [] });

    render(<DirPicker initial={null} selected={null} onChange={onChange} />);
    await screen.findByText("Projects");
    fireEvent.click(screen.getByRole("button", { name: "Projects" }));
    expect(listSpy).toHaveBeenCalledWith("/Users/me/Projects");

    // 导航在途时断线再重连，应自动补拉 /Users/me/Projects 并回传选中
    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    act(() => {
      useMesh.setState({ connection: makeConnected("h1") });
    });
    await waitFor(() => expect(listSpy).toHaveBeenCalledTimes(3));
    expect(listSpy).toHaveBeenLastCalledWith("/Users/me/Projects");
    expect(onChange).toHaveBeenLastCalledWith("/Users/me/Projects");
    navGate.reject(new Error("aborted"));
  });

  it("HubsPage 切换中禁用全部移除按钮并取消已激活的二次确认，防止并发切与删", async () => {
    const switchGate = deferred<void>();
    vi.spyOn(hubActions, "switchHub").mockReturnValue(switchGate.promise);
    useMesh.setState({
      hubId: "h1",
      hubName: "Hub 1",
      connection: makeConnected("h1"),
      sessions: [],
      hubs: [
        { hubId: "h1", name: "Hub 1", lanUrls: [], relayUrl: null, networkMode: "auto" },
        { hubId: "h2", name: "Hub 2", lanUrls: [], relayUrl: null, networkMode: "auto" },
      ],
    });
    render(<HubsPage />);
    const removeBtns = screen.getAllByRole("button", { name: "移除" }) as HTMLButtonElement[];
    fireEvent.click(removeBtns[0]!);
    expect(screen.getByRole("button", { name: "确认移除" })).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "切换" }));
    expect(screen.queryByRole("button", { name: "确认移除" })).toBeNull();
    for (const btn of screen.getAllByRole("button", { name: "移除" }) as HTMLButtonElement[]) {
      expect(btn.disabled).toBe(true);
    }
    await act(async () => {
      switchGate.resolve();
      await Promise.resolve();
    });
    await waitFor(() => {
      for (const btn of screen.getAllByRole("button", { name: "移除" }) as HTMLButtonElement[]) {
        expect(btn.disabled).toBe(false);
      }
    });
  });

  it("DirPicker 非稳定 onChange 不引发请求风暴，且已有目录时失败的手动跳转断线重连不再重发", async () => {
    const listSpy = vi
      .spyOn(hubActions, "listDirs")
      .mockResolvedValueOnce({
        type: "dirs",
        current: "/Users/me",
        parent: "/Users",
        entries: [{ name: "Projects", path: "/Users/me/Projects" }],
      })
      .mockRejectedValueOnce({ code: "not_found", detail: "目录不存在" });
    useMesh.setState({ hubId: "h1", connection: makeConnected("h1"), sessions: [] });

    const { rerender } = render(<DirPicker initial={null} selected={null} onChange={() => {}} />);
    await screen.findByText("Projects");
    rerender(<DirPicker initial={null} selected={null} onChange={() => {}} />);
    rerender(<DirPicker initial={null} selected={null} onChange={() => {}} />);
    expect(listSpy).toHaveBeenCalledTimes(1);

    const filterInput = screen.getByPlaceholderText(/筛选或输入路径/);
    fireEvent.change(filterInput, { target: { value: "/bad" } });
    fireEvent.keyDown(filterInput, { key: "Enter" });
    await screen.findByText(/内容不存在或已被删除/);
    expect(listSpy).toHaveBeenCalledTimes(2);

    // 断线重连不应再次自动请求失败的 /bad
    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    act(() => {
      useMesh.setState({ connection: makeConnected("h1") });
    });
    expect(listSpy).toHaveBeenCalledTimes(2);
  });

  it("AddHubDialog 回车双击仅提交一次配对码并禁用输入框，卸载后不误关弹窗", async () => {
    const gate = deferred<boolean>();
    const addSpy = vi.spyOn(hubActions, "addHub").mockImplementation(() => gate.promise);
    const closeSpy = vi.spyOn(ui, "closeDialog");

    const { unmount } = render(<AddHubDialog />);
    const input = screen.getByPlaceholderText("输入 ma1-… 配对码") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "ma1-test-code" } });
    fireEvent.keyDown(input, { key: "Enter" });
    fireEvent.keyDown(input, { key: "Enter" });

    expect(addSpy).toHaveBeenCalledTimes(1);
    expect(input.disabled).toBe(true);

    unmount();
    await act(async () => {
      gate.resolve(true);
      await Promise.resolve();
    });
    expect(closeSpy).not.toHaveBeenCalled();
  });
});

describe("P2-19: parseShellArgs、McpPage、ServerLogModal 与 ProcessCard", () => {
  it('parseShellArgs 双引号内仅转义 \\" 与 \\\\，保留 Windows 路径和正则并与 formatShellArgs 对称', () => {
    expect(parseShellArgs('"C:\\Users\\demo\\app" "\\d+" "a \\"b\\" c" "end\\\\"')).toEqual({
      args: ["C:\\Users\\demo\\app", "\\d+", 'a "b" c', "end\\"],
      error: null,
    });
    const roundTrip = ["C:\\Program Files\\Tool\\run.exe", "\\d+\\.\\w+", 'say "hi"'];
    expect(parseShellArgs(formatShellArgs(roundTrip))).toEqual({ args: roundTrip, error: null });
  });

  it("ServerLogModal 在 hubId/online 变化时自动关闭并屏蔽旧 Hub 延迟错误", async () => {
    const logGate = deferred<{
      path: string;
      content: string;
      truncated: boolean;
      size_bytes: number;
    }>();
    vi.spyOn(workspace, "readServerLog").mockImplementation(() => logGate.promise);
    vi.spyOn(hubActions, "refreshProcesses").mockResolvedValue(undefined);

    useMesh.setState({
      hubId: "h1",
      hubName: "Hub 1",
      hubs: [
        {
          hubId: "h1",
          name: "Hub 1",
          lanUrls: ["ws://127.0.0.1:39771/ws"],
          relayUrl: null,
          networkMode: "auto",
        },
      ],
      connection: makeConnected("h1"),
      idleMinutes: 30,
      processes: [],
      sessions: [],
      toasts: [],
    });

    render(<HubServicePage />);
    fireEvent.click(screen.getByRole("button", { name: "查看" }));
    expect(screen.getByRole("dialog", { name: "Hub 服务日志" })).toBeTruthy();

    // 切 Hub 时弹窗立即关闭
    act(() => {
      useMesh.setState({ hubId: "h2", connection: makeConnected("h2") });
    });
    expect(screen.queryByRole("dialog", { name: "Hub 服务日志" })).toBeNull();

    // 旧 Hub 的延迟报错不得弹 toast
    await act(async () => {
      logGate.reject({ code: "workspace", detail: "stale hub error" });
      await Promise.resolve();
    });
    expect(useMesh.getState().toasts).toHaveLength(0);
  });

  it("ProcessCard 用 Set 独立维护多行并发休眠忙态，互不覆盖解锁", async () => {
    vi.spyOn(hubActions, "refreshProcesses").mockResolvedValue(undefined);
    const gateA = deferred<void>();
    const gateB = deferred<void>();
    vi.spyOn(hubActions, "sleepSession").mockImplementation((id) =>
      id === "p-a" ? gateA.promise : gateB.promise,
    );

    const base = makeSession({
      id: "p-a",
      title: "会话 A",
      provider: "codex",
      model: "gpt-5",
    });
    useMesh.setState({
      hubId: "h1",
      connection: makeConnected("h1"),
      idleMinutes: 30,
      sessions: [base, { ...base, id: "p-b", title: "会话 B" }],
      processes: [
        {
          session_id: "p-a",
          session_title: "会话 A",
          provider: "codex",
          model: "gpt-5",
          pid: 101,
          memory_bytes: 1024,
          status: "idle",
          started_at: Date.now(),
          last_active_at: Date.now(),
        },
        {
          session_id: "p-b",
          session_title: "会话 B",
          provider: "codex",
          model: "gpt-5",
          pid: 102,
          memory_bytes: 2048,
          status: "idle",
          started_at: Date.now(),
          last_active_at: Date.now(),
        },
      ],
    });

    render(<ProcessCard online />);
    const sleepButtons = screen.getAllByRole("button", { name: "休眠" }) as HTMLButtonElement[];
    const btnA = sleepButtons[0]!;
    const btnB = sleepButtons[1]!;

    fireEvent.click(btnA);
    fireEvent.click(btnB);
    expect(btnA.disabled).toBe(true);
    expect(btnB.disabled).toBe(true);

    // A 完成后 B 仍应保持禁用，直到 B 也完成
    await act(async () => {
      gateA.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(btnA.disabled).toBe(false));
    expect(btnB.disabled).toBe(true);

    await act(async () => {
      gateB.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(btnB.disabled).toBe(false));
  });
});
