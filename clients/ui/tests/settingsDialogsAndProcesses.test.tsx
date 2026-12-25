// 弹窗与设置页修复专项单测：DirPicker 断线自动恢复与重试、AddHubDialog 防重入、AgentDetail 就绪门控与切 Hub 清草稿、NetworkPage 脱敏清草稿、MorePages parseShellArgs 与保存锁、ServerLogModal 与 ProcessCard。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { makeSession, PROVIDERS } from "../src/bridge/mockData";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import * as ui from "../src/state/ui";
import * as workspace from "../src/state/workspace";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { DirPicker } from "../src/views/dialogs/DirPicker";
import { AgentDetail } from "../src/views/settings/AgentPages";
import { HubServicePage, NetworkPage } from "../src/views/settings/HubPages";
import { HubsPage } from "../src/views/settings/LinkPages";
import { formatShellArgs, parseShellArgs } from "../src/views/settings/mcpArgs";
import { AboutPage } from "../src/views/settings/AboutPage";
import { McpPage } from "../src/views/settings/McpPage";
import { initUpdater } from "../src/state/updater";
import { bumpHubEpoch } from "../src/state/rpc";
import { createTestBridge, testConnectedState, testServerInfo } from "./fixtures/bridge";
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
    expect(screen.getByText(/正在连接 Hub/)).toBeTruthy();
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

    const filterInput = screen.getByPlaceholderText(/筛选子目录/);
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

describe("P1-D8a & P1-D8b: AgentDetail 就绪门控与 NetworkPage 脱敏清草稿", () => {
  it("AgentDetail 在 idleMinutes=null 时禁用模型与压缩编辑，切 Hub 或切厂商清空未保存草稿", () => {
    useMesh.setState({
      hubId: "h1",
      connection: makeConnected("h1"),
      idleMinutes: null,
      providers: PROVIDERS,
      autoCompact: {},
    });

    const { rerender } = render(<AgentDetail kind="claude" onBack={() => {}} />);
    const clearBtn = screen.getByRole("button", { name: "清空" }) as HTMLButtonElement;
    const compactInput = screen.getByPlaceholderText(/85%/) as HTMLInputElement;
    expect(clearBtn.disabled).toBe(true);
    expect(compactInput.disabled).toBe(true);

    // 厂商列表先到时，未编辑的输入应跟随晚到的设置基线。
    act(() => {
      useMesh.setState({ idleMinutes: 30, autoCompact: { claude: "82%" } });
    });
    expect(compactInput.disabled).toBe(false);
    expect(compactInput.value).toBe("82%");
    expect(screen.getByRole("button", { name: "保存" })).toHaveProperty("disabled", true);
    fireEvent.change(compactInput, { target: { value: "77%" } });
    expect(compactInput.value).toBe("77%");

    act(() => {
      useMesh.setState({ hubId: "h2", connection: makeConnected("h2"), autoCompact: {} });
    });
    expect(compactInput.value).toBe("");

    // 切厂商同样重置草稿
    fireEvent.change(compactInput, { target: { value: "66%" } });
    rerender(<AgentDetail kind="codex" onBack={() => {}} />);
    const codexInput = screen.getByPlaceholderText(/900K/) as HTMLInputElement;
    expect(codexInput.value).toBe("");
  });

  it("NetworkPage 保存含 ?token= 的同域名中继后清空明文并重置脏态，切 Hub 清空草稿", async () => {
    const saveGate = deferred<boolean>();
    const updateSpy = vi
      .spyOn(hubActions, "updateHubSettings")
      .mockImplementation(() => saveGate.promise);

    useMesh.setState({
      hubId: "h1",
      hubs: [
        {
          hubId: "h1",
          name: "Hub 1",
          lanUrls: ["ws://127.0.0.1:39771/ws"],
          relayUrl: "wss://relay.example.com",
          networkMode: "auto",
        },
        {
          hubId: "h2",
          name: "Hub 2",
          lanUrls: ["ws://127.0.0.1:39772/ws"],
          relayUrl: null,
          networkMode: "auto",
        },
      ],
      connection: makeConnected("h1"),
      relayUrl: "wss://relay.example.com",
    });

    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    const saveBtn = screen.getByRole("button", { name: "保存" }) as HTMLButtonElement;
    fireEvent.change(input, { target: { value: "wss://relay.example.com?token=secret123" } });
    fireEvent.click(saveBtn);
    expect(updateSpy).toHaveBeenCalledTimes(1);
    expect(input.disabled).toBe(true);

    // 后端返回脱敏后的同域 URL，应主动清空输入框里的 ?token= 并复位脏态
    await act(async () => {
      saveGate.resolve(true);
      await Promise.resolve();
    });
    await waitFor(() => expect(input.value).toBe("wss://relay.example.com"));
    expect(saveBtn.disabled).toBe(true);

    // 切 Hub 即使两端 savedRelay 均为 "" 也清空旧草稿
    act(() => {
      useMesh.setState({ relayUrl: null });
    });
    fireEvent.change(input, { target: { value: "wss://draft-only.example.com" } });
    act(() => {
      useMesh.setState({ hubId: "h2", connection: makeConnected("h2"), relayUrl: null });
    });
    expect(input.value).toBe("");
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

  it("McpPage 保存期间锁定表单与编辑按钮，切 Hub 复位删除二次确认", async () => {
    const saveGate = deferred<boolean>();
    vi.spyOn(hubActions, "loadExternalMcps").mockResolvedValue(undefined);
    vi.spyOn(hubActions, "saveExternalMcp").mockImplementation(() => saveGate.promise);

    useMesh.setState({
      hubId: "h1",
      connection: makeConnected("h1"),
      idleMinutes: 30,
      externalMcps: [{ name: "fs", command: "npx", args: ["-y", "mcp-fs"], env: [] }],
    });

    render(<McpPage />);
    // 先触发一次删除进入确认态，切 Hub 后应复位
    fireEvent.click(screen.getByRole("button", { name: "删除" }));
    expect(screen.getByRole("button", { name: "确认删除" })).toBeTruthy();
    act(() => {
      useMesh.setState({ hubId: "h2", connection: makeConnected("h2") });
    });
    expect(screen.queryByRole("button", { name: "确认删除" })).toBeNull();

    // 保存期间锁定表单与行内编辑按钮
    const nameInput = screen.getByPlaceholderText("名称") as HTMLInputElement;
    const cmdInput = screen.getByPlaceholderText("命令") as HTMLInputElement;
    const editBtn = screen.getByRole("button", { name: "编辑" }) as HTMLButtonElement;
    fireEvent.change(nameInput, { target: { value: "demo" } });
    fireEvent.change(cmdInput, { target: { value: "node" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(nameInput.disabled).toBe(true);
    expect(cmdInput.disabled).toBe(true);
    expect(editBtn.disabled).toBe(true);

    await act(async () => {
      saveGate.resolve(true);
      await Promise.resolve();
    });
    await waitFor(() => expect(nameInput.disabled).toBe(false));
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

it("同 Hub 重连后旧请求收尾只释放各自按钮，不覆盖编辑内容", async () => {
  useMesh.setState({
    hubId: "h1",
    connection: makeConnected("h1"),
    idleMinutes: 30,
    providers: PROVIDERS,
    autoCompact: {},
  });
  const model = deferred<void>();
  const refresh = deferred<void>();
  const compact = deferred<boolean>();
  vi.spyOn(hubActions, "setProviderEnabledModels").mockReturnValue(model.promise);
  vi.spyOn(hubActions, "refreshProviders").mockReturnValue(refresh.promise);
  vi.spyOn(hubActions, "setProviderAutoCompact").mockReturnValue(compact.promise);
  const view = render(<AgentDetail kind="claude" onBack={vi.fn()} />);
  const clear = view.getByRole("button", { name: "清空" });
  const detect = view.getByRole("button", { name: "刷新" });
  const input = view.getByPlaceholderText(/85%/);
  fireEvent.click(clear);
  fireEvent.click(detect);
  fireEvent.change(input, { target: { value: "79%" } });
  fireEvent.click(view.getByRole("button", { name: "保存" }));
  for (const el of [clear, detect, input]) expect(el).toHaveProperty("disabled", true);
  bumpHubEpoch();
  await act(async () => {
    model.resolve();
    refresh.resolve();
    compact.resolve(true);
    await Promise.all([model.promise, refresh.promise, compact.promise]);
  });
  for (const el of [clear, detect, input]) expect(el).toHaveProperty("disabled", false);
  expect(input).toHaveProperty("value", "79%");
});

it("镜像保存成功后采用原生端规范化 URL，不遗留脏态", async () => {
  const { bridge } = createTestBridge({
    capabilities: { canAutoUpdate: true },
    getUpdateConfig: async () => ({
      mode: "custom",
      customUrl: "https://old.example/",
      autoCheck: false,
    }),
    setUpdateConfig: async (input) => ({
      ...input,
      customUrl: `${input.customUrl}/`,
    }),
  });
  await initUpdater(bridge);
  const view = render(<AboutPage />);
  const field = view.getByPlaceholderText("https://你的加速镜像域名/");
  fireEvent.change(field, { target: { value: "https://new.example" } });
  fireEvent.click(view.getByRole("button", { name: "保存" }));
  await waitFor(() => expect(field).toHaveProperty("value", "https://new.example/"));
  expect(view.getByRole("button", { name: "保存" })).toHaveProperty("disabled", true);
});
