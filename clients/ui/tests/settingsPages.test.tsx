// 设置页：一项设置一行，改动即时保存；需要填写的内容在弹窗里完成。

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SetUpdateConfigInput } from "../src/bridge/interface";
import { PROVIDERS } from "../src/bridge/mockData";
import type { ExternalMcpServer } from "../src/protocol";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { initUpdater } from "../src/state/updater";
import { AboutPage } from "../src/views/settings/AboutPage";
import { AgentDetail } from "../src/views/settings/AgentPages";
import { NetworkPage } from "../src/views/settings/HubPages";
import { HubServicePage } from "../src/views/settings/HubServicePage";
import { GeneralPage } from "../src/views/settings/LinkPages";
import { McpPage } from "../src/views/settings/McpPage";
import { createTestBridge, testConnectedState, testHub, testLink } from "./fixtures/bridge";
import { deferred, resetMeshState } from "./fixtures/domain";
import { stubInvoke } from "./fixtures/invoke";

beforeEach(() => {
  resetMeshState({
    hubId: "h1",
    hubName: "办公机",
    hubs: [testHub("h1", "办公机")],
    connection: testConnectedState("h1", "办公机"),
    idleMinutes: 30,
  });
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const click = (name: string) => fireEvent.click(screen.getByRole("button", { name }));
const fill = (name: string, value: string) =>
  fireEvent.change(screen.getByRole("textbox", { name }), { target: { value } });

const choose = (label: string, option: string) => {
  fireEvent.click(screen.getByRole("combobox", { name: label }));
  fireEvent.click(screen.getByRole("option", { name: option }));
};

describe("一行一项设置", () => {
  it("自动压缩：选预设即保存；自定义原位填写，回车保存，失败保留内容，Esc 放弃", async () => {
    const save = vi.spyOn(hubActions, "setProviderAutoCompact").mockResolvedValue(true);
    useMesh.setState({ providers: PROVIDERS, autoCompact: { claude: "900000" } });
    const view = render(<AgentDetail kind="claude" onBack={() => undefined} />);
    expect(screen.getByRole("combobox", { name: "自动压缩" }).textContent).toBe("900K");
    choose("自动压缩", "85%");
    expect(save).toHaveBeenLastCalledWith("claude", "85%");
    await waitFor(() =>
      expect(screen.getByRole("combobox", { name: "自动压缩" })).toHaveProperty("disabled", false),
    );

    save.mockResolvedValueOnce(false);
    choose("自动压缩", "自定义…");
    const input = () => screen.getByRole("textbox", { name: "自动压缩" });
    fireEvent.change(input(), { target: { value: " 800K " } });
    fireEvent.keyDown(input(), { key: "Enter" });
    expect(save).toHaveBeenLastCalledWith("claude", "800K");
    await waitFor(() => expect(input()).toHaveProperty("disabled", false));
    expect(input()).toHaveProperty("value", " 800K ");
    // 禁用期间的焦点修正或保存失败后点开别处触发失焦，都不应重复保存或收起输入框。
    fireEvent.blur(input());
    expect(save).toHaveBeenCalledTimes(2);
    expect(input()).toHaveProperty("value", " 800K ");

    save.mockClear();
    fireEvent.keyDown(input(), { key: "Escape" });
    expect(screen.queryByRole("textbox", { name: "自动压缩" })).toBeNull();
    expect(save).not.toHaveBeenCalled();
    view.unmount();

    render(<AgentDetail kind="agy" onBack={() => undefined} />);
    expect(screen.queryByRole("combobox", { name: "自动压缩" })).toBeNull();
  });

  it("下载线路：选自定义后填镜像，保存后显示原生端规范化的地址", async () => {
    const setUpdateConfig = vi.fn(async (input: SetUpdateConfigInput) => ({
      ...input,
      customUrl: input.customUrl && `${input.customUrl}/`,
    }));
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateConfig: async () => ({ mode: "auto", customUrl: "", autoCheck: false }),
      setUpdateConfig,
    });
    await initUpdater(bridge);
    render(<AboutPage />);
    choose("下载线路", "自定义…");
    const input = screen.getByRole("textbox", { name: "下载线路" });
    expect(setUpdateConfig).not.toHaveBeenCalled();
    fireEvent.change(input, { target: { value: "https://mirror.example.com" } });
    fireEvent.blur(input);
    await waitFor(() =>
      expect(screen.getByRole("combobox", { name: "下载线路" }).textContent).toBe(
        "https://mirror.example.com/",
      ),
    );
    expect(setUpdateConfig).toHaveBeenCalledWith({
      mode: "custom",
      customUrl: "https://mirror.example.com",
      autoCheck: false,
    });
  });

  it("中继地址：点开弹窗填写；没改就不提交，避免清掉 Hub 里的口令；填写中断线不丢内容", async () => {
    const save = vi.spyOn(hubActions, "updateHubSettings").mockResolvedValue(true);
    useMesh.setState({ relayUrl: "wss://relay.example.com" });
    render(<NetworkPage />);
    const open = () => fireEvent.click(screen.getByRole("button", { name: /^中继地址/ }));
    open();
    click("保存");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(save).not.toHaveBeenCalled();

    open();
    fill("中继地址", "https://bad.example");
    click("保存");
    expect(screen.getByRole("alert")).toBeTruthy();
    fill("中继地址", "wss://new.example?token=secret");
    act(() => useMesh.setState({ connection: { state: "reconnecting", attempt: 1 } }));
    act(() => useMesh.setState({ connection: testConnectedState("h1", "办公机") }));
    click("保存");
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(save).toHaveBeenCalledWith({ relayUrl: "wss://new.example?token=secret" });
  });
});

describe("外部 MCP", () => {
  const docs: ExternalMcpServer = {
    name: "docs",
    command: "npx",
    args: ["-y", "a b"],
    env: [["HTTP_PROXY", "http://127.0.0.1:7890"]],
  };

  it("没有 MCP 时只有「添加」；填错在弹窗里说明，填对后保存并关闭", async () => {
    const save = vi.spyOn(hubActions, "saveExternalMcp").mockResolvedValue(true);
    useMesh.setState({ externalMcps: [] });
    render(<McpPage />);
    expect(screen.queryByRole("textbox")).toBeNull();
    click("添加");
    expect(screen.getByRole("button", { name: "保存" })).toHaveProperty("disabled", true);

    fill("名称", "mesh_team");
    fill("命令", "npx");
    click("保存");
    expect(screen.getByRole("alert").textContent).toContain("留给内置 MCP");
    fill("名称", "fs");
    fill("环境变量", "坏的一行");
    click("保存");
    expect(screen.getByRole("alert").textContent).toContain("KEY=VALUE");
    expect(save).not.toHaveBeenCalled();

    fill("参数", '-y "a b"');
    fill("环境变量", "PATH=/opt/bin");
    click("保存");
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(save).toHaveBeenCalledWith(
      { name: "fs", command: "npx", args: ["-y", "a b"], env: [["PATH", "/opt/bin"]] },
      undefined,
    );
  });

  it("点一行即编辑：改名一次提交，不能与别的重名，删除需确认", async () => {
    const save = vi.spyOn(hubActions, "saveExternalMcp").mockResolvedValue(true);
    const remove = vi.spyOn(hubActions, "deleteExternalMcp").mockResolvedValue(true);
    useMesh.setState({ externalMcps: [docs, { ...docs, name: "other" }] });
    render(<McpPage />);
    const open = () => fireEvent.click(screen.getByRole("button", { name: /^docs/ }));
    open();
    expect(screen.getByLabelText("环境变量")).toHaveProperty(
      "value",
      "HTTP_PROXY=http://127.0.0.1:7890",
    );
    fill("名称", "Other");
    click("保存");
    expect(screen.getByRole("alert").textContent).toContain("同名");
    fill("名称", "docs2");
    click("保存");
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(save).toHaveBeenCalledWith({ ...docs, name: "docs2" }, "docs");
    expect(remove).not.toHaveBeenCalled();

    open();
    click("删除");
    expect(remove).not.toHaveBeenCalled();
    click("确认删除");
    await waitFor(() => expect(remove).toHaveBeenCalledWith("docs"));
  });

  it("填写途中断线重连不丢内容；保存失败保留弹窗", async () => {
    const gate = deferred<boolean>();
    vi.spyOn(hubActions, "saveExternalMcp").mockReturnValue(gate.promise);
    useMesh.setState({ externalMcps: [docs] });
    render(<McpPage />);
    fireEvent.click(screen.getByRole("button", { name: /^docs/ }));
    fill("命令", "uvx");
    act(() =>
      useMesh.setState({ connection: { state: "reconnecting", attempt: 1 }, externalMcps: [] }),
    );
    expect(screen.getByRole("button", { name: "保存" })).toHaveProperty("disabled", true);
    act(() => useMesh.setState({ connection: testConnectedState("h1", "办公机") }));
    expect(screen.getByLabelText("命令")).toHaveProperty("value", "uvx");

    click("保存");
    const dialog = within(screen.getByRole("dialog"));
    expect(dialog.getByRole("button", { name: "保存中…" })).toHaveProperty("disabled", true);
    await act(async () => gate.resolve(false));
    expect(screen.getByLabelText("命令")).toHaveProperty("value", "uvx");
    expect(dialog.getByRole("button", { name: "保存" })).toHaveProperty("disabled", false);
  });
});

describe("改设置时断线", () => {
  const writes: [string, () => Promise<unknown>][] = [
    ["Hub 名称等整表设置", () => hubActions.updateHubSettings({ idleMinutes: 5 })],
    ["自动压缩", () => hubActions.setProviderAutoCompact("claude", "85%")],
    ["缓存时长", () => hubActions.setClaudeCacheTtl({ main: "1h" })],
    ["显示模型", () => hubActions.toggleProviderModel("claude", "m")],
    ["置顶模型", () => hubActions.togglePinnedModel("claude", "m")],
    ["协作模型", () => hubActions.toggleDelegatedModel("claude", "m")],
    ["MCP 保存", () => hubActions.saveExternalMcp({ name: "a", command: "x", args: [], env: [] })],
    ["MCP 删除", () => hubActions.deleteExternalMcp("a")],
    ["Link 改名", () => hubActions.renameCurrentLink("新名字")],
    ["生成配对码", () => hubActions.createPairingCode()],
    ["停止 Hub", () => hubActions.stopHub()],
  ];
  const errors = () =>
    useMesh
      .getState()
      .toasts.filter((t) => t.tone === "error")
      .map((t) => t.text);

  it.each(writes)("%s：没连上时提示，不发指令", async (_name, write) => {
    const invoke = stubInvoke();
    useMesh.setState({ connection: { state: "disconnected", reason: null } });
    await act(async () => void (await write()));
    expect(errors()).toEqual(["Hub 未连接"]);
    expect(invoke).not.toHaveBeenCalled();
  });

  it("发出后掉线同样提示；已经切到别的 Hub 就不打扰", async () => {
    let reply = deferred<never>();
    stubInvoke().mockImplementation(() => reply.promise);
    const drop = async (after: () => void) => {
      reply = deferred<never>();
      const done = hubActions.updateHubSettings({ idleMinutes: 5 });
      after();
      reply.reject({ code: "disconnected", detail: "" });
      await act(async () => void (await done));
    };
    await drop(() => useMesh.setState({ connection: { state: "reconnecting", attempt: 1 } }));
    expect(errors()).toEqual(["Hub 未连接"]);

    useMesh.setState({ toasts: [], connection: testConnectedState("h1", "办公机") });
    await drop(() => useMesh.setState({ hubId: "h2" }));
    expect(errors()).toEqual([]);
  });
});

it.each([
  { page: "Hub", name: "办公机", view: <HubServicePage />, command: "update_hub_settings" },
  { page: "本机", name: "我的电脑", view: <GeneralPage />, command: "rename_current_link" },
])("$page 名称改到一半断线：提示没保存上，输入的内容留着，连上后回车即保存", async (c) => {
  const invoke = stubInvoke().mockResolvedValue({ type: "ok" });
  const currentLink = testLink("me", "我的电脑");
  useMesh.setState({ currentLink });
  render(c.view);
  fireEvent.click(screen.getByRole("button", { name: c.name }));
  act(() =>
    useMesh.setState({ connection: { state: "disconnected", reason: null }, currentLink: null }),
  );
  const input = screen.getByDisplayValue(c.name);
  fireEvent.change(input, { target: { value: "新名字" } });
  invoke.mockClear();
  await act(async () => void fireEvent.keyDown(input, { key: "Enter" }));
  expect(useMesh.getState().toasts.map((t) => t.text)).toContain("Hub 未连接");
  expect(invoke).not.toHaveBeenCalled();

  act(() => useMesh.setState({ connection: testConnectedState("h1", "办公机"), currentLink }));
  await act(
    async () => void fireEvent.keyDown(screen.getByDisplayValue("新名字"), { key: "Enter" }),
  );
  expect(invoke).toHaveBeenCalledWith(expect.objectContaining({ type: c.command, name: "新名字" }));
  expect(screen.queryByDisplayValue("新名字")).toBeNull();
});
