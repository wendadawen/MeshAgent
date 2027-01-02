// 本机一键连接、中继地址与外部 MCP 综合回归测试。

import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ClientBridge, HubEntry } from "../src/bridge/interface";
import { adoptLocalHubWith, EMPTY_LOCAL_HUB } from "../src/state/localHub";
import { setBridge } from "../src/state/rpc";
import { useMesh } from "../src/state/store";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";
import { parseEnvLines } from "../src/views/settings/mcpArgs";
import { createTestBridge, testHub } from "./fixtures/bridge";

describe("local quick connect", () => {
  const LOCAL_ENTRY: HubEntry = testHub("local-node-1", "本机 Hub", {
    lanUrls: ["ws://127.0.0.1:39771/ws"],
  });

  function makeLocalBridge(overrides: Partial<ClientBridge> = {}): ClientBridge {
    const { bridge } = createTestBridge({
      capabilities: { platform: "macos", canStartLocalHub: true },
      listHubs: vi.fn(async () => [LOCAL_ENTRY]),
      pairHub: vi.fn(async () => LOCAL_ENTRY),
      pairLocalHub: vi.fn(async () => LOCAL_ENTRY),
      localHubStatus: vi.fn(async () => EMPTY_LOCAL_HUB),
      ...overrides,
    });
    if ("pairLocalHub" in overrides && overrides.pairLocalHub === undefined) {
      delete bridge.pairLocalHub;
    }
    return bridge;
  }

  beforeEach(() => {
    useMesh.setState({
      hubs: [],
      hubId: null,
      dialog: { kind: "addHub" },
      toasts: [],
      localHub: EMPTY_LOCAL_HUB,
      connection: { state: "disconnected", reason: null },
    });
  });

  afterEach(() => {
    cleanup();
    setBridge(null);
  });

  it("adoptLocalHubWith prefers pairingCode and falls back to pairLocalHub", async () => {
    const b1 = makeLocalBridge();
    useMesh.setState({
      localHub: {
        supported: true,
        running: true,
        pairingCode: "ma1-first",
        nodeId: "local-node-1",
        canQuickConnect: true,
      },
    });
    expect(await adoptLocalHubWith(b1)).toEqual([LOCAL_ENTRY]);
    expect(b1.pairHub).toHaveBeenCalledWith("ma1-first");
    expect(b1.pairLocalHub).not.toHaveBeenCalled();

    const b2 = makeLocalBridge();
    useMesh.setState({
      localHub: {
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "local-node-1",
        canQuickConnect: true,
      },
    });
    expect(await adoptLocalHubWith(b2)).toEqual([LOCAL_ENTRY]);
    expect(b2.pairHub).not.toHaveBeenCalled();
    expect(b2.pairLocalHub).toHaveBeenCalledTimes(1);

    const b3 = makeLocalBridge({ pairLocalHub: undefined });
    expect(await adoptLocalHubWith(b3)).toEqual([]);
  });

  it("AddHubDialog shows one-click button only when local hub is running and not yet added", async () => {
    const bridge = makeLocalBridge();
    setBridge(bridge);
    useMesh.setState({
      localHub: {
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "local-node-1",
        canQuickConnect: true,
      },
    });

    const { rerender } = render(<AddHubDialog />);
    const btn = screen.getByRole("button", { name: "一键连接" });
    fireEvent.click(btn);
    await waitFor(() => {
      expect(bridge.pairLocalHub).toHaveBeenCalledTimes(1);
    });
    await waitFor(() => {
      expect(useMesh.getState().dialog).toBeNull();
    });

    useMesh.setState({ hubs: [LOCAL_ENTRY], dialog: { kind: "addHub" } });
    rerender(<AddHubDialog />);
    expect(screen.queryByRole("button", { name: "一键连接" })).toBeNull();

    useMesh.setState({
      hubs: [],
      localHub: {
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "local-node-1",
        canQuickConnect: false,
      },
    });
    rerender(<AddHubDialog />);
    expect(screen.queryByRole("button", { name: "一键连接" })).toBeNull();
  });

  it("AddHubDialog surfaces error message when pairLocalHub rejects", async () => {
    const bridge = makeLocalBridge({
      pairLocalHub: vi.fn(async () => {
        throw { code: "pairing_code_invalid", detail: "密钥已失效" };
      }),
    });
    setBridge(bridge);
    useMesh.setState({
      localHub: {
        supported: true,
        running: true,
        pairingCode: null,
        nodeId: "local-node-1",
        canQuickConnect: true,
      },
    });

    render(<AddHubDialog />);
    fireEvent.click(screen.getByRole("button", { name: "一键连接" }));
    await waitFor(() => {
      expect(screen.getByRole("alert")).toBeTruthy();
    });
    expect(useMesh.getState().dialog).not.toBeNull();
  });
});

it("代理与 PATH 等常用环境变量可以直接填写", () => {
  expect(parseEnvLines("HTTP_PROXY=http://127.0.0.1:7890\nPATH=/opt/bin:/usr/bin")).toEqual({
    entries: [
      ["HTTP_PROXY", "http://127.0.0.1:7890"],
      ["PATH", "/opt/bin:/usr/bin"],
    ],
    error: null,
  });
});
