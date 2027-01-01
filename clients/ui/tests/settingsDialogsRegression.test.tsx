// 设置页与弹窗回归测试：并发锁、跨 Hub 隔离、配对与目录校验、草稿保护、焦点管理与离线边界。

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
import { ServerLogModal } from "../src/views/settings/ServerLogModal";
import { SettingsView } from "../src/views/settings/SettingsView";
import { validateRelayUrl } from "../src/views/settings/HubPages";
import { testCaps, testConnectedState, testHub, testLink, testServerInfo } from "./fixtures/bridge";
import { deferred, resetMeshState } from "./fixtures/domain";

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
  resetMeshState({
    hubId: "h1",
    hubName: "Hub h1",
    hubs: [testHub("h1", "Hub h1"), testHub("h2", "Hub h2")],
    connection: { state: "disconnected", reason: null },
    providers: PROVIDERS,
    idleMinutes: 30,
  });
});

describe("设置页并发锁与跨 Hub 隔离", () => {
  it("GeneralPage 切 Hub 失焦不将旧 Link 名写入新 Hub", () => {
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

  it("HubServicePage 停止在途时禁用重启换新按钮；HubsPage 移除 h1 在途时禁用 h2 切换按钮", async () => {
    const stopGate = deferred<void>();
    vi.spyOn(hubActions, "stopHub").mockReturnValue(stopGate.promise);
    const upgradeSpy = vi.spyOn(hubActions, "upgradeLocalHub").mockResolvedValue();
    vi.spyOn(connection, "capabilities").mockReturnValue(
      testCaps({ platform: "macos", canStartLocalHub: true, canAutoUpdate: true }),
    );
    useUpdater.setState({ supported: true, state: { status: "idle", current: "0.9.0" } });
    useMesh.setState({
      hubId: "h1",
      hubName: "Local",
      hubs: [{ ...testHub("h1", "Local"), lanUrls: ["ws://127.0.0.1:4000/ws"] }],
      localHub: { nodeId: "h1", supported: true, running: true, pairingCode: null },
      connection: connected("h1", "Local"),
    });
    const svc = render(<HubServicePage />);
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
    svc.unmount();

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
    fireEvent.click(screen.getAllByRole("button", { name: "移除" })[0]!);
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

  it("AgentDetail 与 ProcessCard 在 online 抖动时不重置动作锁，且进程轮询跳过在途请求", async () => {
    const refreshGate = deferred<void>();
    const refreshSpy = vi
      .spyOn(hubActions, "refreshProviders")
      .mockReturnValue(refreshGate.promise);
    useMesh.setState({ hubId: "h1", connection: connected("h1"), providers: PROVIDERS });
    const detail = render(<AgentDetail kind="claude" onBack={vi.fn()} />);
    const btn = screen.getByRole("button", { name: "刷新" }) as HTMLButtonElement;
    fireEvent.click(btn);
    expect(btn.disabled).toBe(true);
    act(() => useMesh.setState({ connection: { state: "disconnected", reason: null } }));
    act(() => useMesh.setState({ connection: connected("h1") }));
    expect(btn.disabled).toBe(true);
    fireEvent.click(btn);
    expect(refreshSpy).toHaveBeenCalledTimes(1);
    await act(async () => {
      refreshGate.resolve();
      await Promise.resolve();
    });
    await waitFor(() => expect(btn.disabled).toBe(false));
    detail.unmount();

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
    act(() => vi.advanceTimersByTime(15_000));
    expect(pollSpy).toHaveBeenCalledTimes(1);

    const sleepBtn = screen.getByRole("button", { name: "休眠" }) as HTMLButtonElement;
    fireEvent.click(sleepBtn);
    expect(sleepBtn.disabled).toBe(true);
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

describe("AddHubDialog 与 DirPicker 校验、超时与错误边界", () => {
  it("AddHubDialog 原生校验分组配对码、剥离零宽字符、拦 IME Enter、迟到成功并支持重配对关窗", async () => {
    const addSpy = vi.spyOn(hubActions, "addHub").mockResolvedValue(true);
    const first = render(<AddHubDialog />);
    const input = screen.getByPlaceholderText("输入 ma1-… 配对码");
    addSpy.mockResolvedValueOnce(false);
    fireEvent.change(input, { target: { value: "http://evil.example" } });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect(addSpy).toHaveBeenCalledWith("http://evil.example");
    expect((await screen.findByRole("alert")).textContent).toContain("配对失败");
    addSpy.mockClear();

    // IME 上屏伴随 Enter 不误提交
    fireEvent.change(input, { target: { value: "ma1-ime" } });
    fireEvent.compositionStart(input);
    fireEvent.compositionEnd(input);
    fireEvent.keyDown(input, { key: "Enter" });
    expect(addSpy).not.toHaveBeenCalled();

    fireEvent.change(input, { target: { value: "\u200bma1-ab c\u200d123\ufeff " } });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect(addSpy).toHaveBeenCalledWith("ma1-ab c123");
    first.unmount();

    // 原生兑换完成前持续锁定，迟到的成功仍关窗。
    vi.useFakeTimers();
    const closeSpy = vi.spyOn(ui, "closeDialog");
    const pending = deferred<boolean>();
    addSpy.mockReturnValueOnce(pending.promise);
    const timeoutView = render(<AddHubDialog />);
    const tInput = screen.getByPlaceholderText("输入 ma1-… 配对码") as HTMLInputElement;
    fireEvent.change(tInput, { target: { value: "ma1-hang" } });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    expect(tInput.disabled).toBe(true);
    act(() => vi.advanceTimersByTime(20_000));
    expect(tInput.disabled).toBe(true);
    expect(screen.queryByRole("alert")).toBeNull();
    expect((screen.getByRole("button", { name: "关闭" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "关闭" }));
    expect(closeSpy).not.toHaveBeenCalled();
    await act(async () => pending.resolve(true));
    expect(closeSpy).toHaveBeenCalledTimes(1);
    timeoutView.unmount();
    vi.useRealTimers();

    // 后台刷新 hubs 或连接 epoch 变化但本次配对返回 false 时，不得误关弹窗，须保留错误提示。
    useMesh.setState({ hubId: "h1", hubs: [testHub("h1", "Hub A")] });
    vi.spyOn(hubActions, "addHub").mockImplementationOnce(async () => {
      bumpHubEpoch();
      useMesh.setState({ hubs: [testHub("h1", "Hub A Rename")] });
      return false;
    });
    const repairView = render(<AddHubDialog />);
    fireEvent.change(screen.getByPlaceholderText("输入 ma1-… 配对码"), {
      target: { value: "ma1-repair" },
    });
    fireEvent.click(screen.getByRole("button", { name: "连接" }));
    await waitFor(() => expect(screen.getByRole("alert")).toBeTruthy());
    expect(closeSpy).toHaveBeenCalledTimes(1);
    repairView.unmount();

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

  it("DirPicker 重试失败不静默退回主目录、规范化混合斜杠盘符且清空筛选后保持焦点", async () => {
    let calls = 0;
    vi.spyOn(hubActions, "listDirs").mockImplementation(async (dir) => {
      calls += 1;
      if (dir === "/bad") throw { code: "not_found", detail: "目录不存在" };
      return {
        type: "dirs",
        current: "C:/projects\\app",
        parent: "C:/projects",
        entries: [],
      };
    });
    useMesh.setState({ hubId: "h1", connection: connected("h1"), sessions: [] });

    render(<DirPicker initial="/bad" selected={null} onChange={vi.fn()} />);
    await waitFor(() => expect(screen.getByRole("button", { name: "C:" })).toBeTruthy());

    const filterInput = screen.getByPlaceholderText("筛选或输入路径…");
    fireEvent.change(filterInput, { target: { value: "abc" } });
    fireEvent.click(screen.getByRole("button", { name: "清空目录筛选" }));
    expect(document.activeElement).toBe(filterInput);

    fireEvent.change(filterInput, { target: { value: "/bad" } });
    fireEvent.keyDown(filterInput, { key: "Enter" });
    await waitFor(() => expect(screen.getByRole("alert")).toBeTruthy());
    const callsBeforeRetry = calls;
    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    await waitFor(() => expect(calls).toBe(callsBeforeRetry + 1));
    expect(screen.getByRole("alert")).toBeTruthy();
  });
});

describe("MCP、Links、Network、SettingsView 与细节边界", () => {
  it("McpPage 仅填参数显示清空、清除覆盖态、改名删除失败不静默清空、外部删除退编辑态、重连保表单", async () => {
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
    const argsInput = screen.getByPlaceholderText("参数");

    fireEvent.change(argsInput, { target: { value: "--port 3000" } });
    fireEvent.click(screen.getByRole("button", { name: "清空" }));
    expect((argsInput as HTMLInputElement).value).toBe("");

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

    act(() => useMesh.setState({ externalMcps: [] }));
    expect(screen.getByText("添加外部 MCP")).toBeTruthy();
    expect(screen.getByRole("alert").textContent).toContain("已被移除");

    act(() =>
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 2 },
        reconnectGrace: null,
      }),
    );
    expect(screen.getByPlaceholderText("名称")).toBeTruthy();
  });

  it("LinksPage 闪断保留配对码与过期提示；NetworkPage validateRelayUrl 校验与离线保存清草稿", async () => {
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
    const linksView = render(<LinksPage />);
    fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("已过期"));

    fireEvent.click(screen.getByRole("button", { name: "生成配对码" }));
    await screen.findByText("ma1-valid");
    act(() =>
      useMesh.setState({
        connection: { state: "reconnecting", attempt: 1 },
        reconnectGrace: null,
      }),
    );
    expect(screen.getByText("ma1-valid")).toBeTruthy();
    expect(createSpy).toHaveBeenCalledTimes(2);
    linksView.unmount();

    expect(validateRelayUrl("")).toBeNull();
    expect(validateRelayUrl("http://not-wss:99999")).toBeTruthy();
    expect(validateRelayUrl("wss://user:pass@relay.example")).toBeTruthy();
    expect(validateRelayUrl("wss://relay.example/ws#frag")).toBeTruthy();
    expect(validateRelayUrl("wss://relay.example/ws?token=abc")).toBeNull();

    vi.spyOn(hubActions, "setHubNetwork").mockImplementation(async () => {
      useMesh.setState({
        hubs: [{ ...testHub("h1", "Hub 1"), relayUrl: "wss://relay.example/ws" }],
      });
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

  it("SettingsView 导航 ARIA、未保存提示、同步 settingsPage 与窄屏焦点迁移", () => {
    useMesh.setState({
      hubId: "h1",
      hubs: [testHub("h1", "Hub 1")],
      connection: connected("h1"),
      currentLink: testLink("l-h1", "Self"),
      settingsPage: "network",
    });
    const view = render(<SettingsView narrow={false} />);
    const nav = screen.getByRole("navigation", { name: "设置导航" });
    expect(nav.querySelector('[aria-current="page"]')?.textContent).toContain("网络");

    fireEvent.change(screen.getByPlaceholderText("wss://relay.example.com"), {
      target: { value: "wss://dirty.example" },
    });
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
    render(<SettingsView narrow />);
    const aboutNav = screen.getByRole("button", { name: /关于/ });
    aboutNav.focus();
    fireEvent.click(aboutNav);
    expect(document.activeElement).not.toBe(document.body);
    fireEvent.click(screen.getByRole("button", { name: "返回" }));
    expect(document.activeElement).toBe(aboutNav);
  });

  it("AboutPage、AgentsPage、AgentDetail、NotifyPage 与 ServerLogModal 边界回归", async () => {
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

    const onBack = vi.fn();
    useMesh.setState({ providers: [] });
    const missing = render(<AgentDetail kind="claude" onBack={onBack} />);
    fireEvent.click(screen.getByRole("button", { name: "返回列表" }));
    expect(onBack).toHaveBeenCalledTimes(1);
    missing.unmount();

    const setEnabledSpy = vi
      .spyOn(hubActions, "setProviderEnabledModels")
      .mockResolvedValue(undefined);
    const compactSpy = vi.spyOn(hubActions, "setProviderAutoCompact").mockResolvedValue(true);
    const baseModel = PROVIDERS[0]!.models[0]!;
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
        ...baseModel,
        id: `m-${i}`,
        label: i === 0 ? "Alpha" : `Beta ${i}`,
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

    // NotifyPage 电池优化防连点与查询失败提示
    const batGate = deferred<void>();
    vi.spyOn(connection, "capabilities").mockReturnValue(
      testCaps({
        platform: "android",
        hasHardwareKeyboard: false,
        canStartLocalHub: false,
        nativeBackgroundNotify: true,
        canManageBatteryOptimization: true,
        canNativeBrowser: false,
      }),
    );
    const checkBat = vi
      .spyOn(connection, "isIgnoringBatteryOptimizations")
      .mockResolvedValueOnce(false)
      .mockResolvedValueOnce(true)
      .mockRejectedValueOnce(new Error("boom"));
    const reqBat = vi
      .spyOn(connection, "requestIgnoreBatteryOptimizations")
      .mockReturnValue(batGate.promise);
    const enabled = vi
      .spyOn(connection, "notificationsEnabled")
      .mockResolvedValueOnce(false)
      .mockResolvedValue(true);
    const openSettings = vi
      .spyOn(connection, "openNotificationSettings")
      .mockResolvedValue(undefined);
    let resume = () => {};
    vi.spyOn(connection, "subscribeHostResume").mockImplementation((handler) => {
      resume = handler;
      return () => {};
    });
    const notify1 = render(<NotifyPage />);
    fireEvent.click(await screen.findByRole("button", { name: "打开通知设置" }));
    expect(openSettings).toHaveBeenCalledOnce();
    const goBtn = (await screen.findByRole("button", { name: "去设置" })) as HTMLButtonElement;
    fireEvent.click(goBtn);
    expect(goBtn.disabled).toBe(true);
    fireEvent.click(goBtn);
    expect(reqBat).toHaveBeenCalledTimes(1);
    await act(async () => {
      batGate.resolve();
      await Promise.resolve();
    });
    await act(async () => resume());
    expect(enabled).toHaveBeenCalledTimes(2);
    expect(screen.queryByText("系统通知已关闭")).toBeNull();
    notify1.unmount();

    const notify2 = render(<NotifyPage />);
    await waitFor(() => expect(screen.getByText("检测失败")).toBeTruthy());
    expect(checkBat).toHaveBeenCalledTimes(3);
    notify2.unmount();

    // ServerLogModal 离线挂载不发 readServerLog
    const logSpy = vi.spyOn(workspace, "readServerLog");
    useMesh.setState({ hubId: "h1", connection: { state: "disconnected", reason: null } });
    render(<ServerLogModal logPath="/tmp/hub.log" canOpenLocal={false} onClose={vi.fn()} />);
    expect(logSpy).not.toHaveBeenCalled();
  });
});
