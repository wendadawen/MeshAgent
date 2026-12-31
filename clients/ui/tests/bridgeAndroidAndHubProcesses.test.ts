// Android WebMessage 单通道原生桥接与 Hub 进程/设置/MCP 竞态单测。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  copyAndroidText,
  createAndroidKeepAliveTracker,
  getAndroidDeviceModel,
  installAndroidLocalApk,
  requestAndroidCamera,
  type AndroidWebMessageBridge,
  type AndroidWebMessageEvent,
} from "../src/bridge/androidNative";
import { registerHostResume, type HubConnectionState } from "../src/bridge/interface";
import type { Command, Reply, SessionProcessInfo } from "../src/protocol";
import * as connection from "../src/state/connection";
import { clearHubState } from "../src/state/connectionRecovery";
import {
  loadExternalMcps,
  refreshProcesses,
  setHubNetwork,
  togglePinnedModel,
} from "../src/state/hubActions";
import {
  claimReadSyncSeq,
  claimSyncSeq,
  markMcpsScopeSynced,
  nextSyncSeq,
} from "../src/state/hubSync";
import { currentHubEpoch } from "../src/state/rpc";
import { useMesh } from "../src/state/store";
import { testConnectedState, testServerInfo } from "./fixtures/bridge";

interface BridgeCall {
  id: number;
  method: string;
  args: Record<string, unknown>;
}

interface TestAndroidWindow extends Window {
  MeshAndroidBridge?: AndroidWebMessageBridge;
}

function createMockAndroidBridge(
  handler?: (
    call: BridgeCall,
  ) => { ok: true; value: unknown } | { ok: false; error: string } | null,
) {
  const listeners = new Set<(event: AndroidWebMessageEvent) => void>();
  const calls: BridgeCall[] = [];
  const bridge: AndroidWebMessageBridge = {
    addEventListener(_type, listener) {
      listeners.add(listener);
    },
    removeEventListener(_type, listener) {
      listeners.delete(listener);
    },
    postMessage(raw: string) {
      const call = JSON.parse(raw) as BridgeCall;
      calls.push(call);
      if (call.id <= 0 || !handler) return;
      const reply = handler(call);
      if (!reply) return;
      const payload = JSON.stringify({ id: call.id, ...reply });
      for (const listener of listeners) {
        listener({ data: payload });
      }
    },
  };
  return { bridge, calls };
}

function makeConnected(hubId: string, name: string): HubConnectionState {
  return testConnectedState(hubId, name, {
    server: testServerInfo(hubId, name, { version: "0.7.5", data_dir: "/tmp", log_path: "" }),
    latencyMs: 5,
  });
}

function proc(id: string): SessionProcessInfo {
  return {
    session_id: id,
    session_title: id,
    provider: "codex",
    model: "gpt",
    status: "idle",
    pid: 1,
    memory_bytes: 10,
    last_active_at: 1,
    started_at: 1,
  };
}

describe("androidNative WebMessage 单通道桥接与保活防僵尸停服", () => {
  const win = window as TestAndroidWindow;

  beforeEach(() => {
    delete win.MeshAndroidBridge;
  });

  afterEach(() => {
    delete win.MeshAndroidBridge;
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("Activity 重建后空 tracker 收到 disconnected 或 removeHub 仍立即发送 stopKeepAlive 清理僵尸服务", () => {
    const { bridge, calls } = createMockAndroidBridge();
    win.MeshAndroidBridge = bridge;

    const tracker = createAndroidKeepAliveTracker();
    // 重建后 connectedHubs 为空且 lastNotice 为 null，显式 disconnected 不可短路抑制。
    tracker.onState("hub-zombie", { state: "disconnected", reason: null });
    expect(calls.filter((c) => c.method === "stopKeepAlive")).toHaveLength(1);

    // 显式 removeHub 也不因 connectedHubs.delete 返回 false 而短路。
    tracker.removeHub("hub-zombie");
    expect(calls.filter((c) => c.method === "stopKeepAlive")).toHaveLength(2);
    expect(calls.filter((c) => c.method === "startKeepAlive")).toHaveLength(0);
  });

  it("syncSnapshot 全量对账可在有在线 Hub 时更新文案、无在线 Hub 时立即停服", () => {
    const { bridge, calls } = createMockAndroidBridge();
    win.MeshAndroidBridge = bridge;

    const tracker = createAndroidKeepAliveTracker();
    tracker.syncSnapshot([
      ["hub-a", makeConnected("hub-a", "主力 Mac")],
      ["hub-b", { state: "disconnected", reason: null }],
    ]);
    expect(calls).toContainEqual({
      id: 0,
      method: "startKeepAlive",
      args: { title: "MeshAgent", text: "已连接 主力 Mac" },
    });
    expect(calls.filter((c) => c.method === "stopKeepAlive")).toHaveLength(0);

    tracker.syncSnapshot([["hub-a", { state: "disconnected", reason: null }]]);
    expect(calls.filter((c) => c.method === "stopKeepAlive")).toHaveLength(1);
  });

  it("单通道请求回包支持异步返回值、权限提示与超时清理", async () => {
    vi.useFakeTimers();
    const { bridge } = createMockAndroidBridge((call) => {
      if (call.method === "deviceModel") return { ok: true, value: "Pixel 9" };
      if (call.method === "installLocalApk") {
        if (call.args.filePath === "/cache/updates/perm.apk") {
          return { ok: true, value: "permission:请开启安装未知应用" };
        }
        return { ok: true, value: "" };
      }
      if (call.method === "copyText") {
        // 模拟原生未回包，触发有界超时清理。
        return null;
      }
      return { ok: false, error: "未知方法" };
    });
    win.MeshAndroidBridge = bridge;

    await expect(getAndroidDeviceModel()).resolves.toBe("Pixel 9");
    await expect(installAndroidLocalApk("/cache/updates/perm.apk")).resolves.toBe(
      "请开启安装未知应用",
    );
    await expect(installAndroidLocalApk("/cache/updates/ok.apk")).resolves.toBeNull();

    const pendingCopy = copyAndroidText("hello");
    await vi.advanceTimersByTimeAsync(15_001);
    await expect(pendingCopy).resolves.toBeNull();
  });

  it("registerHostResume 在后台 hidden 状态下仍响应原生 mesh-host-resume 切网事件并保持 300ms 去重", () => {
    const handler = vi.fn();
    const visibilitySpy = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    let now = 1_000;
    vi.spyOn(Date, "now").mockImplementation(() => now);

    const off = registerHostResume(handler);
    // 后台切隐藏时 visibilitychange 不应触发。
    document.dispatchEvent(new Event("visibilitychange"));
    expect(handler).not.toHaveBeenCalled();

    // 后台切 5G 由原生派发 mesh-host-resume 必须触发重连唤醒。
    window.dispatchEvent(new Event("mesh-host-resume"));
    expect(handler).toHaveBeenCalledTimes(1);

    // 300ms 去重窗口内连发不重复触发。
    now += 150;
    window.dispatchEvent(new Event("mesh-host-resume"));
    expect(handler).toHaveBeenCalledTimes(1);

    // 超过 300ms 且切回前台时恢复正常触发。
    now += 300;
    visibilitySpy.mockReturnValue("visible");
    document.dispatchEvent(new Event("visibilitychange"));
    expect(handler).toHaveBeenCalledTimes(2);
    off();
  });

  it("requestAndroidCamera 同步失败不永久短路 false，切桥时释放悬空相机请求", async () => {
    const camWin = window as TestAndroidWindow & {
      __meshCameraPermissionResult?: (granted: boolean) => void;
    };
    let shouldThrow = true;
    const bridgeA: AndroidWebMessageBridge = {
      addEventListener() {},
      removeEventListener() {},
      postMessage(raw: string) {
        const call = JSON.parse(raw) as BridgeCall;
        if (call.method === "requestCameraPermission" && shouldThrow) {
          throw new Error("bridge not ready");
        }
      },
    };
    win.MeshAndroidBridge = bridgeA;

    // 1. 首次 postBridgeNotice 同步抛错返回 false，不得把已兑现 Promise 留在 pendingCameraRequest。
    await expect(requestAndroidCamera()).resolves.toBe(false);
    expect(camWin.__meshCameraPermissionResult).toBeUndefined();

    // 2. 桥接恢复后再次申请相机权限应重新派发并在原生回包后解析为 true。
    shouldThrow = false;
    const second = requestAndroidCamera();
    expect(typeof camWin.__meshCameraPermissionResult).toBe("function");
    camWin.__meshCameraPermissionResult?.(true);
    await expect(second).resolves.toBe(true);

    // 3. 在途相机请求遇到桥接切换时，无需预先调用其他桥方法（无预热），直接再调用 requestAndroidCamera 即可自动收尾旧请求并向新桥发起新请求。
    const { bridge: bridgeB, calls: callsB } = createMockAndroidBridge();
    win.MeshAndroidBridge = bridgeB;
    const pendingCam = requestAndroidCamera();
    expect(callsB.filter((c) => c.method === "requestCameraPermission")).toHaveLength(1);

    const { bridge: bridgeC, calls: callsC } = createMockAndroidBridge();
    win.MeshAndroidBridge = bridgeC;
    const third = requestAndroidCamera();
    await expect(pendingCam).resolves.toBe(false);
    expect(callsC.filter((c) => c.method === "requestCameraPermission")).toHaveLength(1);
    camWin.__meshCameraPermissionResult?.(true);
    await expect(third).resolves.toBe(true);

    // 4. 宿主卸载桥接后直接调用 requestAndroidCamera 应清理挂接并返回 true。
    const pendingUnmount = requestAndroidCamera();
    delete win.MeshAndroidBridge;
    await expect(requestAndroidCamera()).resolves.toBe(true);
    await expect(pendingUnmount).resolves.toBe(false);
  });
});

describe("refreshProcesses", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("慢回包不覆盖后发出的进程列表", async () => {
    let releaseSlow: (reply: Reply) => void = () => undefined;
    const slow = new Promise<Reply>((resolve) => {
      releaseSlow = resolve;
    });
    const fresh: Reply = { type: "processes", processes: [proc("new")] };
    const stale: Reply = { type: "processes", processes: [proc("old")] };
    vi.spyOn(connection, "invoke")
      .mockImplementationOnce(() => slow)
      .mockImplementationOnce(async () => fresh);

    useMesh.setState({ processes: [proc("initial")] });
    const first = refreshProcesses();
    const second = refreshProcesses();
    await second;
    expect(useMesh.getState().processes.map((item) => item.session_id)).toEqual(["new"]);

    releaseSlow(stale);
    await first;
    expect(useMesh.getState().processes.map((item) => item.session_id)).toEqual(["new"]);
  });

  it("editSettings 在并发 modelPrefs SyncScope 推进后仍基于 get_hub_settings 最新回包提交，不覆写他端置顶/隐藏模型", async () => {
    let releaseGet!: (reply: Reply) => void;
    const getGate = new Promise<Reply>((resolve) => {
      releaseGet = resolve;
    });
    let submitted: Extract<Command, { type: "update_hub_settings" }> | null = null;
    vi.spyOn(connection, "invoke").mockImplementation(async (cmd) => {
      if (cmd.type === "get_hub_settings") return getGate;
      if (cmd.type === "update_hub_settings") {
        submitted = cmd;
        return {
          type: "hub_settings",
          name: "Hub",
          idle_minutes: 0,
          delegated_models: {},
          max_running_children: 32,
          auto_compact: {},
          browser_mcp_enabled: true,
          relay_url: null,
          model_prefs: {
            by_provider: {},
            hidden_models: { codex: ["legacy-model"] },
            pinned_models: cmd.pinned_models ?? {},
          },
        };
      }
      return { type: "ok" };
    });

    useMesh.setState({
      hubId: "hub-a",
      idleMinutes: 0,
      connection: testConnectedState("hub-a", "Hub"),
      modelPrefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    });

    const task = togglePinnedModel("codex", "gpt-5");
    // 模拟并发 setModel / startChat 在 get_hub_settings 在途期间抢占更高 modelPrefs SyncScope 序号。
    claimSyncSeq("modelPrefs", nextSyncSeq());
    releaseGet({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: null,
      model_prefs: {
        by_provider: {},
        hidden_models: { codex: ["legacy-model"] },
        pinned_models: { codex: ["other-pinned"] },
      },
    });
    expect(await task).toBe(true);
    expect(submitted).not.toBeNull();
    expect(submitted!.pinned_models).toEqual({ codex: ["other-pinned", "gpt-5"] });

    // 若并发读请求已推进 settings 读序号，editSettings 中止提交旧快照
    let releaseStaleGet: ((reply: Reply) => void) | undefined;
    const invokeSpy = vi.spyOn(connection, "invoke").mockImplementation(async (cmd) => {
      if (cmd.type === "get_hub_settings") {
        return new Promise<Reply>((resolve) => {
          releaseStaleGet = resolve;
        });
      }
      return { type: "ok" };
    });
    invokeSpy.mockClear();
    const staleTask = togglePinnedModel("codex", "gpt-6");
    await vi.waitFor(() => expect(releaseStaleGet).toBeTypeOf("function"));
    claimReadSyncSeq("settings", nextSyncSeq());
    releaseStaleGet!({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: null,
      model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    });
    expect(await staleTask).toBe(false);
    expect(invokeSpy.mock.calls.some((c) => c[0].type === "update_hub_settings")).toBe(false);

    // editSettings 同步执行 syncHubRelay；远端 relay_url 非空但归一化失败时不盲目清空本机配置
    const netSpy = vi.spyOn(connection, "updateHubNetwork").mockResolvedValue({
      hubId: "hub-a",
      name: "Hub",
      lanUrls: [],
      relayUrl: "wss://saved.example.com",
      networkMode: "auto",
    });
    useMesh.setState({
      hubs: [
        {
          hubId: "hub-a",
          name: "Hub",
          lanUrls: [],
          relayUrl: "wss://saved.example.com",
          networkMode: "auto",
        },
      ],
    });
    invokeSpy.mockImplementation(async (cmd) => ({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: cmd.type === "get_hub_settings" ? "wss://中文.bad/ws" : "wss://saved.example.com",
      model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    }));
    await togglePinnedModel("codex", "gpt-7");
    expect(netSpy).not.toHaveBeenCalled();

    // 纯 \uFEFF 不可被 JS .trim() 误判为空串清空本机中继；并发 setHubNetwork 推进 netSeq 后在途 editSettings 不得覆盖本机 relayUrl
    invokeSpy.mockImplementation(async () => ({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: "\ufeff",
      model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    }));
    await togglePinnedModel("codex", "gpt-8");
    expect(netSpy).not.toHaveBeenCalled();

    let releaseRaceGet: ((reply: Reply) => void) | undefined;
    invokeSpy.mockClear();
    invokeSpy.mockImplementation(async (cmd) => {
      if (cmd.type === "get_hub_settings") {
        return new Promise<Reply>((resolve) => {
          releaseRaceGet = resolve;
        });
      }
      return {
        type: "hub_settings",
        name: "Hub",
        idle_minutes: 0,
        delegated_models: {},
        max_running_children: 32,
        auto_compact: {},
        browser_mcp_enabled: true,
        relay_url: "wss://old.example.com",
        model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
      };
    });
    const raceTask = togglePinnedModel("codex", "gpt-9");
    await vi.waitFor(() => expect(releaseRaceGet).toBeTypeOf("function"));
    await setHubNetwork({ relayUrl: "wss://new.example.com" });
    netSpy.mockClear();
    releaseRaceGet!({
      type: "hub_settings",
      name: "Hub",
      idle_minutes: 0,
      delegated_models: {},
      max_running_children: 32,
      auto_compact: {},
      browser_mcp_enabled: true,
      relay_url: "wss://old.example.com",
      model_prefs: { by_provider: {}, hidden_models: {}, pinned_models: {} },
    });
    expect(await raceTask).toBe(true);
    expect(netSpy).not.toHaveBeenCalled();
  });

  it("setHubNetwork 不再在 updateHubNetwork 后冗余触发 connectHub", async () => {
    const updateSpy = vi.spyOn(connection, "updateHubNetwork").mockResolvedValue({
      hubId: "hub-a",
      name: "Hub",
      lanUrls: ["ws://127.0.0.1:4000/ws"],
      relayUrl: "wss://relay.example.com",
      networkMode: "auto",
    });
    const connectSpy = vi.spyOn(connection, "connectHub").mockResolvedValue(undefined);
    useMesh.setState({
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub"),
    });
    expect(
      await setHubNetwork({ networkMode: "relay_only", relayUrl: "wss://relay.example.com" }),
    ).toBe(true);
    expect(updateSpy).toHaveBeenCalledTimes(1);
    expect(connectSpy).not.toHaveBeenCalled();
  });

  it("loadExternalMcps 返回布尔成功状态、推进 mcpsSyncedRev，并发让出序号与切 Hub 均单调递增", async () => {
    useMesh.setState({
      hubId: "hub-a",
      connection: testConnectedState("hub-a", "Hub"),
      mcpsSyncedRev: 0,
    });
    vi.spyOn(connection, "invoke").mockResolvedValueOnce({
      type: "external_mcps",
      servers: [{ name: "demo", command: "npx", args: [], env: [] }],
    });
    expect(await loadExternalMcps()).toBe(true);
    expect(useMesh.getState().externalMcps.map((s) => s.name)).toEqual(["demo"]);
    expect(useMesh.getState().mcpsSyncedRev).toBe(1);

    // 模拟并发 refreshHub 抢占更高读序号且已完成同步：loadExternalMcps 返回 false，不再重复虚增 mcpsSyncedRev
    let releaseSlow!: (reply: Reply) => void;
    vi.spyOn(connection, "invoke").mockImplementationOnce(
      () =>
        new Promise<Reply>((resolve) => {
          releaseSlow = resolve;
        }),
    );
    const revBefore = useMesh.getState().mcpsSyncedRev;
    const slowLoad = loadExternalMcps();
    claimReadSyncSeq("mcps", nextSyncSeq());
    markMcpsScopeSynced(currentHubEpoch());
    releaseSlow({ type: "external_mcps", servers: [] });
    expect(await slowLoad).toBe(false);
    expect(useMesh.getState().mcpsSyncedRev).toBe(revBefore);

    const revBeforeReset = useMesh.getState().mcpsSyncedRev;
    clearHubState("hub-a", null);
    expect(useMesh.getState().mcpsSyncedRev).toBe(revBeforeReset + 1);

    useMesh.setState({ hubId: "hub-a", connection: testConnectedState("hub-a", "Hub") });
    vi.spyOn(connection, "invoke").mockRejectedValueOnce({ code: "timeout", detail: "超时" });
    expect(await loadExternalMcps()).toBe(false);
  });
});
