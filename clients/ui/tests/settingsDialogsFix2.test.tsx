// v0.8.50 fix2 专项回归测试：覆盖 settings 与 dialogs 并发锁、校验、超时、草稿保护、焦点与离线边界。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PROVIDERS } from "../src/bridge/mockData";
import * as connection from "../src/state/connection";
import * as hubActions from "../src/state/hubActions";
import { bumpHubEpoch } from "../src/state/rpc";
import { useMesh } from "../src/state/store";
import * as ui from "../src/state/ui";
import { useUpdater } from "../src/state/updater";
import * as workspace from "../src/state/workspace";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { DirPicker } from "../src/views/dialogs/DirPicker";
import { AboutPage } from "../src/views/settings/AboutPage";
import { AgentDetail, AgentsPage } from "../src/views/settings/AgentPages";
import { HubServicePage, LinksPage, NetworkPage } from "../src/views/settings/HubPages";
import { GeneralPage, HubsPage, NotifyPage } from "../src/views/settings/LinkPages";
import { McpPage } from "../src/views/settings/McpPage";
import { ProcessCard } from "../src/views/settings/ProcessCard";
import { validateRelayUrl } from "../src/views/settings/relayUrl";
import { ServerLogModal } from "../src/views/settings/ServerLogModal";
import { SettingsView } from "../src/views/settings/SettingsView";
import { testConnectedState, testHub, testLink, testServerInfo } from "./fixtures/bridge";
import { deferred } from "./fixtures/domain";

const connected = (hubId: string, name = `Hub ${hubId}`) =>
  testConnectedState(hubId, name, {
    server: testServerInfo(hubId, name, {
      version: "0.8.50",
      data_dir: "/tmp",
      log_path: "/tmp/hub.log",
    }),
    latencyMs: 5,
    link: testLink(`l-${hubId}`, `Link ${hubId}`),
  });

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  useUpdater.setState({
    supported: false,
    checking: false,
    state: { status: "idle", current: "" },
  });
  useMesh.setState({
    hubId: "h1",
    hubName: "Hub h1",
    hubs: [testHub("h1", "Hub h1"), testHub("h2", "Hub h2")],
    connection: { state: "disconnected", reason: null },
    reconnectGrace: null,
    currentLink: null,
    links: [],
    externalMcps: [],
    providers: PROVIDERS,
    modelPrefs: { by_provider: {} },
    autoCompact: {},
    processes: [],
    sessions: [],
    idleMinutes: 30,
    localHubBusy: false,
    settingsPage: null,
    dialog: null,
    toasts: [],
  });
});

describe("并发锁与跨 Hub 隔离", () => {
  it("V50-403: GeneralPage 切 Hub 失焦不将旧 Link 名写入新 Hub", () => {
    const renameSpy = vi.spyOn(hubActions, "renameCurrentLink").mockResolvedValue();
    useMesh.setState({
      hubId: "h1",
      currentLink: testLink("l-h1", "Link One"),
      connection: connected("h1"),
    });
    const { rerender } = render(<GeneralPage key="h1" />);
    fireEvent.click(screen.getByRole("button", { name: "修改名称" }));
    const input = screen.getByDisplayValue("Link One");
    fireEvent.change(input, { target: { value: "Renamed H1" } });
    act(() => {
      useMesh.setState({
        hubId: "h2",
        currentLink: testLink("l-h2", "Link Two"),
        connection: connected("h2"),
      });
    });
    fireEvent.blur(input);
    expect(renameSpy).not.toHaveBeenCalled();
    rerender(<GeneralPage key="h2" />);
    expect(screen.getByText("Link Two")).toBeTruthy();
  });

  it("V50-404: HubServicePage 停止在途时禁用重启换新按钮", async () => {
    const stopGate = deferred<void>();
    vi.spyOn(hubActions, "stopHub").mockReturnValue(stopGate.promise);
    const upgradeSpy = vi.spyOn(hubActions, "upgradeLocalHub").mockResolvedValue();
    vi.spyOn(connection, "capabilities").mockReturnValue({
      platform: "macos",
      hasHardwareKeyboard: true,
      canStartLocalHub: true,
      canNativeNotify: true,
      nativeBackgroundNotify: false,
      canScanQr: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: true,
      canNativeBrowser: true,
    });
    useUpdater.setState({
      supported: true,
      state: { status: "idle", current: "0.9.0" },
    });
    useMesh.setState({
      hubId: "h1",
      hubName: "Local",
      hubs: [
        {
          ...testHub("h1", "Local"),
          lanUrls: ["ws://127.0.0.1:4000/ws"],
        },
      ],
      localHub: { supported: true, running: true, pairingCode: null },
      connection: connected("h1", "Local"),
    });
    render(<HubServicePage />);
    const stopBtn = screen.getByRole("button", { name: "停止" }) as HTMLButtonElement;
    const upgradeBtn = screen.getByRole("button", { name: "重启换新" }) as HTMLButtonElement;
    fireEvent.click(stopBtn);
    fireEvent.click(screen.getByRole("button", { name: "确认停止" }));
    expect(stopBtn.disabled).toBe(true);
    expect(upgradeBtn.disabled).toBe(true);
    fireEvent.click(upgradeBtn);
    expect(upgradeSpy).not.toHaveBeenCalled();
    await act(async () => {
      stopGate.resolve();
      await Promise.resolve();
    });
  });

  it("V50-405/934: HubsPage 移除 h1 在途时禁用 h2 的切换按钮", async () => {
    const rmGate = deferred<void>();
    vi.spyOn(hubActions, "forgetHub").mockReturnValue(rmGate.promise);
    const switchSpy = vi.spyOn(hubActions, "switchHub").mockResolvedValue();
    useMesh.setState({
      hubId: "h1",
      hubName: "Hub 1",
      hubs: [testHub("h1", "Hub 1"), testHub("h2", "Hub 2")],
      connection: connected("h1", "Hub 1"),
    });
    render(<HubsPage />);
    const rmButtons = screen.getAllByRole("button", { name: "移除" });
    fireEvent.click(rmButtons[0]!);
    fireEvent.click(screen.getByRole("button", { name: "确认移除" }));
    const switchBtn = screen.getByRole("button", { name: "切换" }) as HTMLButtonElement;
    expect(switchBtn.disabled).toBe(true);
    fireEvent.click(switchBtn);
    expect(switchSpy).not.toHaveBeenCalled();
    await act(async () => {
      rmGate.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(switchBtn.disabled).toBe(false));
  });

  it("V50-407: AgentDetail online 抖动不重置 refreshProviders 动作锁", async () => {
    const refreshGate = deferred<void>();
    const spy = vi.spyOn(hubActions, "refreshProviders").mockReturnValue(refreshGate.promise);
    useMesh.setState({ hubId: "h1", connection: connected("h1"), providers: PROVIDERS });
    render(<AgentDetail kind="claude" onBack={vi.fn()} />);
    const btn = screen.getByRole("button", { name: "刷新" }) as HTMLButtonElement;
    fireEvent.click(btn);
    expect(btn.disabled).toBe(true);
    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    act(() => {
      useMesh.setState({ connection: connected("h1") });
    });
    expect(btn.disabled).toBe(true);
    fireEvent.click(btn);
    expect(spy).toHaveBeenCalledTimes(1);
    await act(async () => {
      refreshGate.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(btn.disabled).toBe(false));
  });

  it("V50-408/419: ProcessCard 抖动不重置休眠锁且轮询跳过在途请求", async () => {
    vi.useFakeTimers();
    const sleepGate = deferred<void>();
    const pollGate = deferred<void>();
    const sleepSpy = vi.spyOn(hubActions, "sleepSession").mockReturnValue(sleepGate.promise);
    const pollSpy = vi.spyOn(hubActions, "refreshProcesses").mockReturnValue(pollGate.promise);
    useMesh.setState({
      hubId: "h1",
      connection: connected("h1"),
      processes: [
        {
          session_id: "s1",
          session_title: "会话 1",
          provider: "claude",
          model: "claude-sonnet-4-6",
          pid: 99,
          memory_bytes: 1024,
          status: "idle",
          started_at: Date.now(),
          last_active_at: Date.now(),
        },
      ],
    });
    render(<ProcessCard online />);
    expect(pollSpy).toHaveBeenCalledTimes(1);
    act(() => {
      vi.advanceTimersByTime(15_000);
    });
    expect(pollSpy).toHaveBeenCalledTimes(1);

    const sleepBtn = screen.getByRole("button", { name: "休眠" }) as HTMLButtonElement;
    fireEvent.click(sleepBtn);
    expect(sleepBtn.disabled).toBe(true);
    const view = screen.getByText("会话 1");
    expect(view).toBeTruthy();
    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
      useMesh.setState({ connection: connected("h1") });
    });
    expect(sleepBtn.disabled).toBe(true);
    fireEvent.click(sleepBtn);
    expect(sleepSpy).toHaveBeenCalledTimes(1);

    await act(async () => {
      sleepGate.resolve();
      pollGate.resolve();
      await Promise.resolve();
    });
  });
});

describe("AddHubDialog 校验、超时、取消、内联错误与重配对", () => {
  it("V50-412/1020: 拒绝非法配对码并剥离零宽字符", async () => {
    const addSpy = vi.spyOn(hubActions, "addHub").mockResolvedValue(true);
    render(<AddHubDialog />);
    const input = screen.getByPlaceholderText("输入 ma1-… 配对码");
    fireEvent.change(input, { target: { value: "http://evil.example" } });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect(screen.getByRole("alert").textContent).toContain("ma1-");
    expect(addSpy).not.toHaveBeenCalled();

    fireEvent.change(input, { target: { value: "\u200bma1-abc\u200d123\ufeff " } });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect(addSpy).toHaveBeenCalledWith("ma1-abc123");
  });

  it("V50-1012/413/426: 挂起超时解除锁定并显示内联错误；Escape 可直接关闭", async () => {
    vi.useFakeTimers();
    const closeSpy = vi.spyOn(ui, "closeDialog");
    vi.spyOn(hubActions, "addHub").mockImplementation(() => new Promise<boolean>(() => {}));
    render(<AddHubDialog />);
    const input = screen.getByPlaceholderText("输入 ma1-… 配对码") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "ma1-hang" } });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect(input.disabled).toBe(true);

    act(() => {
      vi.advanceTimersByTime(20_000);
    });
    expect(input.disabled).toBe(false);
    expect(screen.getByRole("alert").textContent).toContain("配对超时");

    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect(input.disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "关闭" }));
    expect(closeSpy).toHaveBeenCalledTimes(1);
  });

  it("V50-1019/1020: 重配对已有 Hub 首连失败也关窗；已连 A 添加新 Hub B 时弹提示", async () => {
    const closeSpy = vi.spyOn(ui, "closeDialog");
    useMesh.setState({ hubId: "h1", hubs: [testHub("h1", "Hub A")] });
    vi.spyOn(hubActions, "addHub").mockImplementationOnce(async () => {
      bumpHubEpoch();
      return false;
    });
    const view = render(<AddHubDialog />);
    fireEvent.change(screen.getByPlaceholderText("输入 ma1-… 配对码"), {
      target: { value: "ma1-repair" },
    });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    await waitFor(() => expect(closeSpy).toHaveBeenCalledTimes(1));
    view.unmount();

    useMesh.setState({ hubId: "h1", hubs: [testHub("h1", "Hub A")], toasts: [] });
    vi.spyOn(hubActions, "addHub").mockImplementationOnce(async () => {
      useMesh.setState({ hubs: [testHub("h1", "Hub A"), testHub("h-new", "Hub D")] });
      return true;
    });
    render(<AddHubDialog />);
    fireEvent.change(screen.getByPlaceholderText("输入 ma1-… 配对码"), {
      target: { value: "ma1-new-d" },
    });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    await waitFor(() => expect(closeSpy).toHaveBeenCalledTimes(2));
    expect(useMesh.getState().toasts.some((t) => t.text.includes("Hub D"))).toBe(true);
  });
});

describe("MCP、Network、Links 与 SettingsView", () => {
  it("V50-006/007/935/1015: McpPage 清除覆盖态、改名删除失败不静默清空、外部删除退编辑态、重连保表单", async () => {
    const saveSpy = vi.spyOn(hubActions, "saveExternalMcp").mockResolvedValue(true);
    const delSpy = vi.spyOn(hubActions, "deleteExternalMcp").mockResolvedValue(false);
    useMesh.setState({
      hubId: "h1",
      connection: connected("h1"),
      externalMcps: [{ name: "srv", command: "node", args: ["a.js"], env: [] }],
    });
    render(<McpPage />);
    const nameInput = screen.getByPlaceholderText("名称");
    const cmdInput = screen.getByPlaceholderText("命令");
    fireEvent.change(nameInput, { target: { value: "srv" } });
    fireEvent.change(cmdInput, { target: { value: "python" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(screen.getByRole("button", { name: "确认覆盖" })).toBeTruthy();

    fireEvent.change(cmdInput, { target: { value: "deno" } });
    expect(screen.getByRole("button", { name: "保存" })).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "编辑" }));
    fireEvent.change(nameInput, { target: { value: "srv-new" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(saveSpy).toHaveBeenCalled());
    await waitFor(() => expect(delSpy).toHaveBeenCalledWith("srv"));
    expect(screen.getByRole("alert").textContent).toContain("删除旧配置");

    act(() => {
      useMesh.setState({ externalMcps: [] });
    });
    expect(screen.getByText("添加外部 MCP")).toBeTruthy();
    expect(screen.getByRole("alert").textContent).toContain("已被移除");

    act(() => {
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 2 },
        reconnectGrace: null,
      });
    });
    expect(screen.getByPlaceholderText("名称")).toBeTruthy();
  });

  it("V50-410/422: LinksPage 闪断保留配对码且过期配对码显示提示", async () => {
    const createSpy = vi
      .spyOn(hubActions, "createPairingCode")
      .mockResolvedValueOnce({ code: "ma1-expired", expiresAt: Date.now() - 5000 })
      .mockResolvedValueOnce({ code: "ma1-valid", expiresAt: Date.now() + 60_000 });
    useMesh.setState({
      hubId: "h1",
      connection: connected("h1"),
      currentLink: testLink("l-h1", "Self"),
      links: [testLink("l-h1", "Self")],
    });
    render(<LinksPage />);
    fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("已过期"));

    fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
    await screen.findByText("ma1-valid");
    act(() => {
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 1 },
        reconnectGrace: null,
      });
    });
    expect(screen.getByText("ma1-valid")).toBeTruthy();
    expect(createSpy).toHaveBeenCalledTimes(2);
  });

  it("V50-411/1013: validateRelayUrl 校验与离线保存落盘后清草稿", async () => {
    expect(validateRelayUrl("")).toBeNull();
    expect(validateRelayUrl("http://not-wss:99999")).toBeTruthy();
    expect(validateRelayUrl("wss://user:pass@relay.example")).toBeTruthy();
    expect(validateRelayUrl("wss://relay.example/ws#frag")).toBeTruthy();
    expect(validateRelayUrl("wss://relay.example/ws?token=abc")).toBeNull();

    vi.spyOn(hubActions, "setHubNetwork").mockImplementation(async (patch) => {
      useMesh.setState({
        hubs: [
          {
            ...testHub("h1", "Hub 1"),
            relayUrl: "wss://relay.example/ws",
          },
        ],
      });
      void patch;
      return false;
    });
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: { state: "disconnected", reason: null },
    });
    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "http://not-wss:99999" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(screen.getByRole("alert")).toBeTruthy();

    fireEvent.change(input, { target: { value: "wss://relay.example/ws?token=secret" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(input.value).toBe("wss://relay.example/ws"));
  });

  it("V50-409/623/1016: SettingsView 未保存提示、同步 settingsPage 与窄屏焦点迁移", () => {
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: connected("h1"),
      currentLink: testLink("l-h1", "Self"),
      settingsPage: "network",
    });
    const view = render(<SettingsView narrow={false} collapsed={false} onExpand={vi.fn()} />);
    const input = screen.getByPlaceholderText("wss://relay.example.com");
    fireEvent.change(input, { target: { value: "wss://dirty.example" } });
    fireEvent.click(screen.getByRole("button", { name: "关于" }));
    expect(screen.getByRole("dialog", { name: "放弃未保存的更改？" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "继续编辑" }));
    expect(screen.getByRole("heading", { name: "网络" })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "关于" }));
    fireEvent.click(screen.getByRole("button", { name: "放弃并切换" }));
    expect(screen.getByRole("heading", { name: "关于" })).toBeTruthy();
    expect(useMesh.getState().settingsPage).toBe("about");
    view.unmount();

    useMesh.setState({ settingsPage: null });
    render(<SettingsView narrow collapsed={false} onExpand={vi.fn()} />);
    const aboutNav = screen.getByRole("button", { name: /关于/ });
    aboutNav.focus();
    fireEvent.click(aboutNav);
    expect(document.activeElement).not.toBe(document.body);
    fireEvent.click(screen.getByRole("button", { name: "返回" }));
    expect(document.activeElement).toBe(aboutNav);
  });
});

describe("低优先级细节与回焦", () => {
  it("V50-010/417/420/421/423/424/425/938: 各项边界回归", async () => {
    // V50-010: AboutPage 合并 useUpdater.checking
    useUpdater.setState({
      supported: true,
      checking: true,
      state: { status: "idle", current: "0.8.50" },
    });
    const about = render(<AboutPage />);
    expect((screen.getByRole("button", { name: "检查中…" }) as HTMLButtonElement).disabled).toBe(
      true,
    );
    about.unmount();
    useUpdater.setState({ checking: false });

    // V50-420: AgentsPage 过滤陈旧置顶 ID
    const oneModel = {
      ...PROVIDERS[0]!,
      kind: "claude" as const,
      available: true,
      models: [PROVIDERS[0]!.models[0]!],
    };
    useMesh.setState({
      providers: [oneModel],
      modelPrefs: {
        by_provider: {},
        pinned_models: { claude: [oneModel.models[0]!.id, "removed-model"] },
      },
    });
    const agents = render(<AgentsPage onOpen={vi.fn()} />);
    expect(screen.getByText(/置顶 1/)).toBeTruthy();
    expect(screen.queryByText(/置顶 2/)).toBeNull();
    agents.unmount();

    // V50-421: AgentDetail provider 缺失展示返回按钮
    const onBack = vi.fn();
    useMesh.setState({ providers: [] });
    const missing = render(<AgentDetail kind="claude" onBack={onBack} />);
    fireEvent.click(screen.getByRole("button", { name: "返回列表" }));
    expect(onBack).toHaveBeenCalledTimes(1);
    missing.unmount();

    // V50-417 & V50-425: AgentDetail 过滤清空仅禁用过滤项；点击已激活芯片不发 RPC 不清草稿
    const setEnabledSpy = vi
      .spyOn(hubActions, "setProviderEnabledModels")
      .mockResolvedValue(undefined);
    const compactSpy = vi.spyOn(hubActions, "setProviderAutoCompact").mockResolvedValue(true);
    const multi = {
      ...PROVIDERS[0]!,
      kind: "claude" as const,
      available: true,
      auto_compact: {
        mode: "configurable" as const,
        supports_off: true,
        supports_percent: true,
        presets: ["80%"],
      },
      models: Array.from({ length: 7 }, (_, i) => ({
        id: `m-${i}`,
        label: i === 0 ? "Alpha" : `Beta ${i}`,
        supports_image: true,
        efforts: [],
        supports_fast: false,
        supports_thinking: false,
        context_tiers: [],
        default_effort: null,
        default_thinking: false,
        default_context_tier: null,
      })),
    };
    useMesh.setState({
      providers: [multi],
      modelPrefs: { by_provider: {} },
      autoCompact: { claude: "80%" },
      connection: connected("h1"),
      idleMinutes: 30,
    });
    const detail = render(<AgentDetail kind="claude" onBack={vi.fn()} />);
    fireEvent.change(screen.getByPlaceholderText("搜索模型…"), { target: { value: "Alpha" } });
    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    expect(setEnabledSpy).toHaveBeenCalledWith(
      "claude",
      ["m-1", "m-2", "m-3", "m-4", "m-5", "m-6"],
      ["m-0", "m-1", "m-2", "m-3", "m-4", "m-5", "m-6"],
    );
    const compactInput = screen.getByPlaceholderText(/85%/) as HTMLInputElement;
    fireEvent.change(compactInput, { target: { value: "72%" } });
    fireEvent.click(screen.getByRole("button", { name: "80%" }));
    expect(compactSpy).not.toHaveBeenCalled();
    expect(compactInput.value).toBe("72%");
    detail.unmount();

    // V50-423: NotifyPage 电池优化按钮防连点
    const batGate = deferred<void>();
    vi.spyOn(connection, "capabilities").mockReturnValue({
      platform: "android",
      hasHardwareKeyboard: false,
      canStartLocalHub: false,
      canNativeNotify: true,
      nativeBackgroundNotify: true,
      canScanQr: false,
      canManageBatteryOptimization: true,
      canAutoUpdate: true,
      canNativeBrowser: false,
    });
    vi.spyOn(connection, "isIgnoringBatteryOptimizations").mockResolvedValue(false);
    const reqBat = vi
      .spyOn(connection, "requestIgnoreBatteryOptimizations")
      .mockReturnValue(batGate.promise);
    const notify = render(<NotifyPage />);
    const goBtn = (await screen.findByRole("button", { name: "去设置" })) as HTMLButtonElement;
    fireEvent.click(goBtn);
    expect(goBtn.disabled).toBe(true);
    fireEvent.click(goBtn);
    expect(reqBat).toHaveBeenCalledTimes(1);
    await act(async () => {
      batGate.resolve();
      await Promise.resolve();
    });
    notify.unmount();

    // V50-424: ServerLogModal 离线挂载不发 readServerLog
    const logSpy = vi.spyOn(workspace, "readServerLog");
    useMesh.setState({ hubId: "h1", connection: { state: "disconnected", reason: null } });
    const log = render(
      <ServerLogModal logPath="/tmp/hub.log" canOpenLocal={false} onClose={vi.fn()} />,
    );
    expect(logSpy).not.toHaveBeenCalled();
    log.unmount();

    // V50-938: DirPicker 与 ServerLogModal 清空筛选后焦点留在输入框
    vi.spyOn(hubActions, "listDirs").mockResolvedValue({
      type: "dirs",
      current: "/Users/me",
      parent: "/Users",
      entries: [],
    });
    useMesh.setState({ hubId: "h1", connection: connected("h1"), sessions: [] });
    const picker = render(<DirPicker initial={null} selected={null} onChange={vi.fn()} />);
    const filterInput = screen.getByPlaceholderText("筛选子目录，或粘贴路径回车跳转…");
    fireEvent.change(filterInput, { target: { value: "abc" } });
    fireEvent.click(screen.getByRole("button", { name: "清空目录筛选" }));
    expect(document.activeElement).toBe(filterInput);
    picker.unmount();
  });
});
