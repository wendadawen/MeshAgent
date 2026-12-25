// 中继草稿不被连接抖动冲掉，以及外部 MCP 受限环境变量的提交前拦截。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { NetworkPage } from "../src/views/settings/HubPages";
import { parseEnvLines } from "../src/views/settings/mcpArgs";
import { McpPage } from "../src/views/settings/McpPage";
import { testConnectedState, testServerInfo } from "./fixtures/bridge";
import { deferred } from "./fixtures/domain";

const connected = (hubId: string) =>
  testConnectedState(hubId, `Hub ${hubId}`, {
    server: testServerInfo(hubId, `Hub ${hubId}`, {
      version: "0.7.2",
      data_dir: "/tmp",
      log_path: "/tmp/hub.log",
    }),
    latencyMs: 5,
  });

const hub = (hubId: string, relayUrl: string | null) => ({
  hubId,
  name: hubId,
  lanUrls: ["ws://127.0.0.1:39771/ws"],
  relayUrl,
  networkMode: "auto" as const,
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("中继草稿与 MCP 环境变量", () => {
  it("连接抖动和远端回写不冲掉未保存草稿，保存成功回填本次规范化地址", async () => {
    const saveGate = deferred<boolean>();
    const updateSpy = vi
      .spyOn(hubActions, "updateHubSettings")
      .mockImplementation(() => saveGate.promise);

    useMesh.setState({
      hubId: "h1",
      hubs: [hub("h1", "wss://relay.example.com"), hub("h2", "")],
      connection: connected("h1"),
      relayUrl: "wss://relay.example.com",
    });
    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "wss://draft.example.com/path/" } });

    act(() => {
      useMesh.setState({
        connection: { state: "disconnected", reason: null },
        relayUrl: "wss://hijack.example.com",
        hubs: [hub("h1", "wss://hijack.example.com"), hub("h2", "")],
      });
    });
    expect(input.value).toBe("wss://draft.example.com/path/");

    act(() => {
      useMesh.setState({ connection: connected("h1"), relayUrl: "wss://relay.example.com" });
    });
    expect(input.value).toBe("wss://draft.example.com/path/");

    fireEvent.change(input, { target: { value: "wss://typed.example.com/extra/?token=secret" } });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(updateSpy).toHaveBeenCalledWith({
      relayUrl: "wss://typed.example.com/extra/?token=secret",
    });

    act(() => {
      useMesh.setState({
        connection: { state: "disconnected", reason: null },
        relayUrl: "wss://late.example.com",
        hubs: [hub("h1", "wss://late.example.com"), hub("h2", "")],
      });
    });
    expect(input.value).toBe("wss://typed.example.com/extra/?token=secret");

    await act(async () => {
      saveGate.resolve(true);
      await Promise.resolve();
    });
    await waitFor(() => expect(input.value).toBe("wss://typed.example.com/extra"));
    expect(input.value).not.toBe("wss://late.example.com");

    act(() => {
      useMesh.setState({ hubId: "h2", connection: connected("h2"), relayUrl: null });
    });
    expect(input.value).toBe("");
  });

  it("未编辑时实时跟随异步同步到达的 relayUrl，不误亮保存按钮；主动清空才进入脏态", async () => {
    const updateSpy = vi.spyOn(hubActions, "updateHubSettings").mockResolvedValue(true);

    useMesh.setState({
      hubId: "h1",
      hubs: [hub("h1", null)],
      connection: connected("h1"),
      relayUrl: null,
    });
    render(<NetworkPage />);
    const input = screen.getByPlaceholderText("wss://relay.example.com") as HTMLInputElement;
    const saveBtn = screen.getByRole("button", { name: "保存" }) as HTMLButtonElement;
    expect(input.value).toBe("");
    expect(saveBtn.disabled).toBe(true);

    // 异步拉取到 Hub 已配置的 WSS 中继地址：输入框同步展示且保存按钮仍禁用，防止误点清空。
    act(() => {
      useMesh.setState({
        relayUrl: "wss://synced.example.com",
        hubs: [hub("h1", "wss://synced.example.com")],
      });
    });
    expect(input.value).toBe("wss://synced.example.com");
    expect(saveBtn.disabled).toBe(true);
    expect(updateSpy).not.toHaveBeenCalled();

    // 用户主动清空输入框后才允许提交清空。
    fireEvent.change(input, { target: { value: "" } });
    expect(saveBtn.disabled).toBe(false);
    fireEvent.click(saveBtn);
    await waitFor(() => expect(updateSpy).toHaveBeenCalledWith({ relayUrl: "" }));
  });

  it("提交前拦截受限 MCP 环境变量，合法变量名仍可解析", async () => {
    expect(parseEnvLines("LD_PRELOAD=/tmp/evil.so")).toEqual({
      entries: [],
      error: "第 1 行不允许配置受限环境变量「LD_PRELOAD」",
    });
    expect(parseEnvLines("dyld_insert_libraries=/tmp/a.dylib").error).toContain(
      "dyld_insert_libraries",
    );
    expect(parseEnvLines("PATH=/bin\nLD_AUDIT=x").error).toContain("第 2 行");
    expect(parseEnvLines("LD_PRELOAD_EXTRA=1")).toEqual({
      entries: [["LD_PRELOAD_EXTRA", "1"]],
      error: null,
    });
    expect(parseEnvLines("API_TOKEN=ok")).toEqual({
      entries: [["API_TOKEN", "ok"]],
      error: null,
    });

    vi.spyOn(hubActions, "loadExternalMcps").mockResolvedValue(undefined);
    const save = vi.spyOn(hubActions, "saveExternalMcp").mockResolvedValue(true);
    useMesh.setState({
      hubId: "h1",
      connection: connected("h1"),
      externalMcps: [],
      idleMinutes: 30,
    });
    render(<McpPage />);
    fireEvent.change(screen.getByPlaceholderText("名称"), { target: { value: "docs" } });
    fireEvent.change(screen.getByPlaceholderText("命令"), { target: { value: "node" } });
    fireEvent.change(screen.getByPlaceholderText("每行一条 KEY=VALUE"), {
      target: { value: "DYLD_LIBRARY_PATH=/tmp/lib" },
    });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    expect(screen.getByText(/不允许配置受限环境变量「DYLD_LIBRARY_PATH」/)).toBeTruthy();
    expect(save).not.toHaveBeenCalled();
  });

  it("McpPage 同 Hub 断线重连保留表单草稿但复位删除确认态，切 Hub 时清空草稿", () => {
    vi.spyOn(hubActions, "loadExternalMcps").mockResolvedValue(undefined);
    useMesh.setState({
      hubId: "h1",
      connection: connected("h1"),
      externalMcps: [{ name: "fs", command: "npx", args: [], env: [] }],
      idleMinutes: 30,
    });
    render(<McpPage />);
    fireEvent.change(screen.getByPlaceholderText("名称"), { target: { value: "my-mcp" } });
    fireEvent.change(screen.getByPlaceholderText("命令"), { target: { value: "uvx" } });
    fireEvent.click(screen.getByRole("button", { name: "删除" }));
    expect(screen.getByRole("button", { name: "确认删除" })).toBeTruthy();

    // 同 Hub 断线再重连：草稿完整保留，删除二次确认态复位
    act(() => {
      useMesh.setState({ connection: { state: "disconnected", reason: null } });
    });
    act(() => {
      useMesh.setState({ connection: connected("h1") });
    });
    expect((screen.getByPlaceholderText("名称") as HTMLInputElement).value).toBe("my-mcp");
    expect((screen.getByPlaceholderText("命令") as HTMLInputElement).value).toBe("uvx");
    expect(screen.queryByRole("button", { name: "确认删除" })).toBeNull();

    // 切换 Hub 后表单草稿清空
    act(() => {
      useMesh.setState({ hubId: "h2", connection: connected("h2") });
    });
    expect((screen.getByPlaceholderText("名称") as HTMLInputElement).value).toBe("");
    expect((screen.getByPlaceholderText("命令") as HTMLInputElement).value).toBe("");
  });
});
