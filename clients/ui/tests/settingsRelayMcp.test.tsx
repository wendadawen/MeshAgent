// 中继草稿不被连接抖动冲掉，以及外部 MCP 受限环境变量的提交前拦截。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import * as hubActions from "../src/state/hubActions";
import { useMesh } from "../src/state/store";
import { NetworkPage } from "../src/views/settings/HubPages";
import { parseEnvLines } from "../src/views/settings/mcpArgs";
import { McpPage } from "../src/views/settings/MorePages";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

const connected = (hubId: string) => ({
  state: "connected" as const,
  server: {
    node_id: hubId,
    name: `Hub ${hubId}`,
    version: "0.7.2",
    platform: "macos",
    data_dir: "/tmp",
    log_path: "/tmp/hub.log",
  },
  latestSeq: 1,
  latencyMs: 5,
  via: "lan" as const,
  link: null,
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
});
