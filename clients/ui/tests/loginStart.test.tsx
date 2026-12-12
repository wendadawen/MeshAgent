// 桌面端「登录时启动 Hub」开关回归测试（全程使用纯前端模拟桥，不操作真实登录项、配置或 Hub）。

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type {
  BridgeCapabilities,
  ClientBridge,
  HubConnectionState,
  HubEntry,
  LocalHubStatus,
} from "../src/bridge/interface";
import type { Command, Reply } from "../src/protocol";
import { connectHub, startConnection } from "../src/state/connection";
import { setHubAutoStart } from "../src/state/hubActions";
import { usePrefs } from "../src/state/prefs";
import { useMesh } from "../src/state/store";
import { HubServicePage } from "../src/views/settings/HubPages";

const LOCAL_HUB: HubEntry = {
  hubId: "hub-local",
  name: "本机 Mac",
  lanUrls: ["ws://127.0.0.1:4132/ws"],
  relayUrl: null,
  networkMode: "auto",
};

const REMOTE_HUB: HubEntry = {
  hubId: "hub-remote",
  name: "远端主机",
  lanUrls: ["ws://192.168.1.20:4132/ws"],
  relayUrl: null,
  networkMode: "auto",
};

function makeConnected(hub: HubEntry): HubConnectionState {
  return {
    state: "connected",
    server: {
      node_id: hub.hubId,
      name: hub.name,
      version: "0.5.31",
      platform: "macos",
      data_dir: "/tmp/meshagent-mock",
      log_path: "/tmp/meshagent-mock/server.log",
    },
    latestSeq: 1,
    latencyMs: 3,
    via: "lan",
  };
}

async function setupMock(opts: {
  hub: HubEntry;
  hubs?: HubEntry[];
  connected?: boolean;
  caps?: Partial<BridgeCapabilities>;
  localHub?: LocalHubStatus;
  omitSetter?: boolean;
  onSetAutoStart?: (enabled: boolean, current: LocalHubStatus) => Promise<LocalHubStatus>;
}) {
  const hubs = opts.hubs ?? [opts.hub];
  const connected = opts.connected ?? true;
  let localStatus: LocalHubStatus = opts.localHub ?? {
    supported: true,
    running: connected,
    pairingCode: null,
    autoStartSupported: true,
    autoStartEnabled: false,
  };
  const sent: Command[] = [];
  const caps: BridgeCapabilities = {
    platform: "macos",
    canStartLocalHub: true,
    canNativeNotify: false,
    nativeBackgroundNotify: false,
    canManageBatteryOptimization: false,
    canAutoUpdate: false,
    canScanQr: false,
    hasHardwareKeyboard: true,
    ...opts.caps,
  };
  const setLocalHubAutoStart = vi.fn(async (enabled: boolean): Promise<LocalHubStatus> => {
    if (opts.onSetAutoStart) {
      localStatus = await opts.onSetAutoStart(enabled, localStatus);
      return localStatus;
    }
    localStatus = { ...localStatus, autoStartEnabled: enabled };
    return localStatus;
  });
  const startLocalHub = vi.fn(async () => undefined);
  const updateState = { status: "idle" as const, current: "0.5.31" };
  const updateConfig = {
    mode: "auto" as const,
    customUrl: "",
    autoCheck: false,
    builtinMirrors: [],
  };
  const bridge: ClientBridge = {
    capabilities: caps,
    listHubs: vi.fn(async () => hubs),
    pairHub: vi.fn(async () => opts.hub),
    removeHub: vi.fn(async () => undefined),
    updateHubNetwork: vi.fn(async () => opts.hub),
    connect: vi.fn(async () => undefined),
    disconnect: vi.fn(async () => undefined),
    getHubState: vi.fn(async (hubId: string): Promise<HubConnectionState> => {
      const target = hubs.find((item) => item.hubId === hubId) ?? opts.hub;
      return connected ? makeConnected(target) : { state: "disconnected", reason: null };
    }),
    invoke: vi.fn(async (_hubId: string, command: Command): Promise<Reply> => {
      sent.push(command);
      switch (command.type) {
        case "current_link":
          return {
            type: "link",
            id: "l-self",
            name: "MacBook Pro",
            level: "admin",
            paired_at: 1_000,
            last_seen_at: 2_000,
          };
        case "list_links":
          return { type: "links", links: [] };
        case "list_sessions":
          return { type: "sessions", sessions: [] };
        case "list_providers":
          return { type: "providers", providers: [] };
        case "get_hub_settings":
          return {
            type: "hub_settings",
            name: opts.hub.name,
            idle_minutes: 15,
            enabled_models: {},
            delegated_models: {},
            relay_url: null,
            auto_compact: {},
          };
        case "probe_provider_quotas":
          return { type: "quotas", quotas: [] };
        case "list_external_mcps":
          return { type: "external_mcps", servers: [] };
        case "list_processes":
          return { type: "processes", processes: [] };
        default:
          return { type: "ok" };
      }
    }),
    subscribe: vi.fn(() => () => undefined),
    onBackRequest: vi.fn(() => () => undefined),
    onHostResume: vi.fn(() => () => undefined),
    localHubStatus: vi.fn(async () => localStatus),
    startLocalHub,
    ...(opts.omitSetter ? {} : { setLocalHubAutoStart }),
    notify: vi.fn(async () => undefined),
    syncNotifyPrefs: vi.fn(async () => undefined),
    isIgnoringBatteryOptimizations: vi.fn(async () => true),
    requestIgnoreBatteryOptimizations: vi.fn(async () => undefined),
    requestCamera: vi.fn(async () => true),
    openExternal: vi.fn(async () => undefined),
    getUpdateState: vi.fn(async () => updateState),
    checkUpdate: vi.fn(async () => updateState),
    installUpdate: vi.fn(async () => undefined),
    getUpdateConfig: vi.fn(async () => updateConfig),
    setUpdateConfig: vi.fn(async () => updateConfig),
  };

  useMesh.setState({ toasts: [] });
  usePrefs.setState({ lastHubId: opts.hub.hubId });
  const stop = startConnection(bridge);
  await waitFor(() => {
    const s = useMesh.getState();
    expect(s.hubId).toBe(opts.hub.hubId);
    expect(s.connection.state).toBe(connected ? "connected" : "disconnected");
    if (caps.canStartLocalHub) {
      expect(s.localHub).toEqual(localStatus);
    }
  });
  sent.length = 0;

  return { stop, sent, startLocalHub, setLocalHubAutoStart };
}

afterEach(() => {
  cleanup();
  useMesh.setState({ toasts: [] });
});

describe("本机登录时启动 Hub 开关", () => {
  it("初始化只读不写且不启服务；本机支持时显式切换才写回执且不启停 Hub", async () => {
    const env = await setupMock({
      hub: LOCAL_HUB,
      connected: false,
      localHub: {
        supported: true,
        running: false,
        pairingCode: null,
        autoStartSupported: true,
        autoStartEnabled: false,
      },
    });
    try {
      render(<HubServicePage />);
      const toggle = screen.getByRole("switch", { name: "登录时启动 Hub" });
      expect(toggle.getAttribute("aria-checked")).toBe("false");
      expect(env.setLocalHubAutoStart).not.toHaveBeenCalled();
      expect(env.startLocalHub).not.toHaveBeenCalled();

      fireEvent.click(toggle);
      await waitFor(() => expect(toggle.getAttribute("aria-checked")).toBe("true"));
      expect(env.setLocalHubAutoStart).toHaveBeenCalledWith(true);
      expect(useMesh.getState().toasts.at(-1)?.text).toBe("已开启登录时启动 Hub");
      expect(env.startLocalHub).not.toHaveBeenCalled();
      expect(env.sent.some((cmd) => cmd.type === "stop_hub")).toBe(false);
      expect(useMesh.getState().localHub.running).toBe(false);

      fireEvent.click(toggle);
      await waitFor(() => expect(toggle.getAttribute("aria-checked")).toBe("false"));
      expect(env.setLocalHubAutoStart).toHaveBeenLastCalledWith(false);
      expect(useMesh.getState().toasts.at(-1)?.text).toBe("已关闭登录时启动 Hub");
      expect(env.startLocalHub).not.toHaveBeenCalled();
      expect(env.sent.some((cmd) => cmd.type === "stop_hub")).toBe(false);
    } finally {
      env.stop();
    }
  });

  it("远端主机与无能力端隐藏开关，且动作层拒绝误改本机登录项", async () => {
    const remoteEnv = await setupMock({
      hub: REMOTE_HUB,
      hubs: [LOCAL_HUB, REMOTE_HUB],
    });
    try {
      render(<HubServicePage />);
      expect(screen.queryByRole("switch", { name: "登录时启动 Hub" })).toBeNull();
      expect(await setHubAutoStart(true)).toBe(false);
      expect(remoteEnv.setLocalHubAutoStart).not.toHaveBeenCalled();
    } finally {
      remoteEnv.stop();
      cleanup();
    }

    const unsupportedCases = [
      {
        localHub: {
          supported: true,
          running: true,
          pairingCode: null,
          autoStartSupported: false,
          autoStartEnabled: false,
        },
      },
      {
        localHub: { supported: true, running: true, pairingCode: null },
      },
      {
        omitSetter: true,
      },
      {
        caps: { platform: "android" as const, canStartLocalHub: false },
        localHub: { supported: false, running: false, pairingCode: null },
      },
    ];
    for (const extra of unsupportedCases) {
      const env = await setupMock({ hub: LOCAL_HUB, ...extra });
      try {
        render(<HubServicePage />);
        expect(screen.queryByRole("switch", { name: "登录时启动 Hub" })).toBeNull();
        expect(await setHubAutoStart(true)).toBe(false);
        expect(env.setLocalHubAutoStart).not.toHaveBeenCalled();
      } finally {
        env.stop();
        cleanup();
      }
    }
  });

  it("失败与未生效回执不虚报状态，且切换主机时不泄漏旧提示或卡住禁用", async () => {
    let settle!: (value: LocalHubStatus) => void;
    let mode: "reject" | "mismatch" | "defer" = "reject";
    const env = await setupMock({
      hub: LOCAL_HUB,
      hubs: [LOCAL_HUB, REMOTE_HUB],
      onSetAutoStart: async (_enabled, current) => {
        if (mode === "reject") {
          throw { code: "forbidden", detail: "同名登录项冲突" };
        }
        if (mode === "mismatch") {
          return { ...current, autoStartEnabled: false };
        }
        return new Promise<LocalHubStatus>((resolve) => {
          settle = resolve;
        });
      },
    });
    try {
      render(<HubServicePage />);
      const toggle = screen.getByRole("switch", { name: "登录时启动 Hub" });

      fireEvent.click(toggle);
      await waitFor(() =>
        expect(useMesh.getState().toasts.some((t) => t.detail === "同名登录项冲突")).toBe(true),
      );
      expect(toggle.getAttribute("aria-checked")).toBe("false");
      expect((toggle as HTMLButtonElement).disabled).toBe(false);

      useMesh.setState({ toasts: [] });
      mode = "mismatch";
      fireEvent.click(toggle);
      await waitFor(() =>
        expect(useMesh.getState().toasts.some((t) => t.detail === "登录启动状态未生效")).toBe(true),
      );
      expect(toggle.getAttribute("aria-checked")).toBe("false");

      useMesh.setState({ toasts: [] });
      mode = "defer";
      fireEvent.click(toggle);
      await waitFor(() => expect((toggle as HTMLButtonElement).disabled).toBe(true));

      await act(async () => {
        await connectHub(REMOTE_HUB.hubId);
      });
      expect(screen.queryByRole("switch", { name: "登录时启动 Hub" })).toBeNull();

      await act(async () => {
        settle({
          supported: true,
          running: true,
          pairingCode: null,
          autoStartSupported: true,
          autoStartEnabled: true,
        });
        await Promise.resolve();
      });
      expect(useMesh.getState().toasts).toHaveLength(0);

      await act(async () => {
        await connectHub(LOCAL_HUB.hubId);
      });
      const restored = screen.getByRole("switch", { name: "登录时启动 Hub" });
      expect(restored.getAttribute("aria-checked")).toBe("true");
      expect((restored as HTMLButtonElement).disabled).toBe(false);
      expect(env.startLocalHub).not.toHaveBeenCalled();
    } finally {
      env.stop();
    }
  });
});
