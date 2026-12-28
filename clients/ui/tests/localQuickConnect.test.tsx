// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ClientBridge, HubEntry } from "../src/bridge/interface";
import { adoptLocalHubWith, EMPTY_LOCAL_HUB } from "../src/state/localHub";
import { setBridge } from "../src/state/rpc";
import { useMesh } from "../src/state/store";
import { AddHubDialog } from "../src/views/dialogs/AddHubDialog";

const LOCAL_ENTRY: HubEntry = {
  hubId: "local-node-1",
  name: "本机 Hub",
  lanUrls: ["ws://127.0.0.1:39771/ws"],
  relayUrl: null,
  networkMode: "auto",
};

function makeBridge(overrides: Partial<ClientBridge> = {}): ClientBridge {
  return {
    capabilities: {
      platform: "macos",
      canStartLocalHub: true,
      canNativeNotify: false,
      nativeBackgroundNotify: false,
      canManageBatteryOptimization: false,
      canAutoUpdate: false,
      canScanQr: false,
      hasHardwareKeyboard: true,
      canNativeBrowser: false,
    },
    listHubs: vi.fn(async () => [LOCAL_ENTRY]),
    pairHub: vi.fn(async () => LOCAL_ENTRY),
    pairLocalHub: vi.fn(async () => LOCAL_ENTRY),
    removeHub: vi.fn(async () => undefined),
    updateHubNetwork: vi.fn(async () => LOCAL_ENTRY),
    connect: vi.fn(async () => undefined),
    disconnect: vi.fn(async () => undefined),
    getHubState: vi.fn(async () => ({ state: "disconnected" as const, reason: null })),
    invoke: vi.fn(async () => ({ type: "ok" as const })),
    subscribe: vi.fn(() => () => undefined),
    onBackRequest: vi.fn(() => () => undefined),
    onHostResume: vi.fn(() => () => undefined),
    localHubStatus: vi.fn(async () => EMPTY_LOCAL_HUB),
    startLocalHub: vi.fn(async () => undefined),
    notify: vi.fn(async () => undefined),
    takePendingNotification: vi.fn(async () => null),
    syncNotifyPrefs: vi.fn(async () => undefined),
    isIgnoringBatteryOptimizations: vi.fn(async () => true),
    requestIgnoreBatteryOptimizations: vi.fn(async () => undefined),
    requestCamera: vi.fn(async () => true),
    openExternal: vi.fn(async () => undefined),
    getUpdateState: vi.fn(async () => ({ status: "idle" as const, current: "0.1.0" })),
    checkUpdate: vi.fn(async () => ({ status: "idle" as const, current: "0.1.0" })),
    installUpdate: vi.fn(async () => undefined),
    getUpdateConfig: vi.fn(async () => ({
      mode: "auto" as const,
      customUrl: "",
      autoCheck: true,
    })),
    setUpdateConfig: vi.fn(async () => ({
      mode: "auto" as const,
      customUrl: "",
      autoCheck: true,
    })),
    ...overrides,
  };
}

describe("local quick connect", () => {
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
    const b1 = makeBridge();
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

    const b2 = makeBridge();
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

    const b3 = makeBridge({ pairLocalHub: undefined });
    expect(await adoptLocalHubWith(b3)).toEqual([]);
  });

  it("AddHubDialog shows one-click button only when local hub is running and not yet added", async () => {
    const bridge = makeBridge();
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
    const btn = screen.getByRole("button", { name: "连接本机 Hub" });
    fireEvent.click(btn);
    await waitFor(() => {
      expect(bridge.pairLocalHub).toHaveBeenCalledTimes(1);
    });
    await waitFor(() => {
      expect(useMesh.getState().dialog).toBeNull();
    });

    // 已在 hubs 列表中时不再重复展示一键入口。
    useMesh.setState({ hubs: [LOCAL_ENTRY], dialog: { kind: "addHub" } });
    rerender(<AddHubDialog />);
    expect(screen.queryByRole("button", { name: "连接本机 Hub" })).toBeNull();

    // 不具备 canQuickConnect 时也不展示一键入口。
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
    expect(screen.queryByRole("button", { name: "连接本机 Hub" })).toBeNull();
  });

  it("AddHubDialog surfaces error message when pairLocalHub rejects", async () => {
    const bridge = makeBridge({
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
    fireEvent.click(screen.getByRole("button", { name: "连接本机 Hub" }));
    await waitFor(() => {
      expect(screen.getByRole("alert")).toBeTruthy();
    });
    expect(useMesh.getState().dialog).not.toBeNull();
  });
});
