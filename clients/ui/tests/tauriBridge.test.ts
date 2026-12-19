// Tauri 通信桥冷启动监听就绪守卫（P1-E2）与主动断连/移除 Hub 同步 Android 保活（P1-E3）回归测试。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AndroidWebMessageBridge } from "../src/bridge/androidNative";
import type { BridgeEvent, UpdateState } from "../src/bridge/interface";

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: tauriMocks.invoke,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: tauriMocks.listen,
}));

import { createTauriBridge } from "../src/bridge/tauri";

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

interface TestAndroidWindow extends Window {
  MeshAndroidBridge?: AndroidWebMessageBridge;
}

function createKeepAliveMockBridge() {
  const startKeepAlive = vi.fn();
  const stopKeepAlive = vi.fn();
  const bridge: AndroidWebMessageBridge = {
    postMessage(raw: string) {
      const msg = JSON.parse(raw) as { method: string; args?: { title?: string; text?: string } };
      if (msg.method === "startKeepAlive") {
        startKeepAlive(msg.args?.title, msg.args?.text);
      } else if (msg.method === "stopKeepAlive") {
        stopKeepAlive();
      }
    },
  };
  return { bridge, startKeepAlive, stopKeepAlive };
}

describe("tauri bridge 监听守卫与 Android 保活同步", () => {
  const win = window as TestAndroidWindow;

  beforeEach(() => {
    tauriMocks.invoke.mockReset();
    tauriMocks.listen.mockReset();
    delete win.MeshAndroidBridge;
  });

  afterEach(() => {
    delete win.MeshAndroidBridge;
    vi.restoreAllMocks();
  });

  it("takePendingNotification 与 checkUpdate 均等待 listenerReady 完成后再调用底层 invoke", async () => {
    const listenReady = deferred<() => void>();
    tauriMocks.listen.mockReturnValue(listenReady.promise);
    const updateReply: UpdateState = { status: "idle", current: "0.7.2" };
    tauriMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mesh_take_pending_notification") {
        return { hubId: "hub-a", sessionId: "s1", kind: "done" };
      }
      if (cmd === "mesh_update_check") return updateReply;
      return undefined;
    });

    const bridge = createTauriBridge();
    const off = bridge.subscribe(() => undefined);

    const pendingNotify = bridge.takePendingNotification!();
    const pendingUpdate = bridge.checkUpdate();
    await Promise.resolve();
    await Promise.resolve();
    expect(tauriMocks.invoke).not.toHaveBeenCalled();

    listenReady.resolve(() => undefined);
    await expect(pendingNotify).resolves.toEqual({
      hubId: "hub-a",
      sessionId: "s1",
      kind: "done",
    });
    await expect(pendingUpdate).resolves.toEqual(updateReply);
    expect(tauriMocks.invoke).toHaveBeenCalledWith("mesh_take_pending_notification");
    expect(tauriMocks.invoke).toHaveBeenCalledWith("mesh_update_check");
    off();
  });

  it("主动 disconnect 与 removeHub 立即同步更新 Android 前台保活并在集合为空时停服", async () => {
    const { bridge: androidBridge, startKeepAlive, stopKeepAlive } = createKeepAliveMockBridge();
    win.MeshAndroidBridge = androidBridge;

    let emitEvent: ((ev: { payload: BridgeEvent }) => void) | null = null;
    tauriMocks.listen.mockImplementation(
      async (_name: string, cb: (ev: { payload: BridgeEvent }) => void) => {
        emitEvent = cb;
        return () => undefined;
      },
    );
    const disconnectGate = deferred<void>();
    const removeGate = deferred<void>();
    tauriMocks.invoke.mockImplementation((cmd: string) => {
      if (cmd === "mesh_disconnect") return disconnectGate.promise;
      if (cmd === "mesh_remove_hub") return removeGate.promise;
      return Promise.resolve();
    });

    const bridge = createTauriBridge();
    const off = bridge.subscribe(() => undefined);
    await Promise.resolve();

    const makeConnected = (hubId: string, name: string): BridgeEvent => ({
      kind: "state_changed",
      hubId,
      connection: {
        state: "connected",
        server: {
          node_id: hubId,
          name,
          version: "0.7.2",
          platform: "macos",
          data_dir: "/tmp",
          log_path: "",
        },
        latestSeq: 1,
        latencyMs: 3,
        via: "lan",
        link: null,
      },
    });

    emitEvent!({ payload: makeConnected("hub-a", "主机 A") });
    emitEvent!({ payload: makeConnected("hub-b", "主机 B") });
    expect(startKeepAlive).toHaveBeenLastCalledWith("MeshAgent", "已连接 主机 A 等 2 台 Hub");

    // 主动断开 hub-a：未等底层 IPC 回包也立即更新保活通知为仅剩主机 B。
    const pDisc = bridge.disconnect("hub-a");
    expect(startKeepAlive).toHaveBeenLastCalledWith("MeshAgent", "已连接 主机 B");
    expect(stopKeepAlive).not.toHaveBeenCalled();
    disconnectGate.resolve();
    await pDisc;

    // 主动移除最后一台 hub-b：即使未收到 state_changed(disconnected)，也立即停止保活服务。
    const pRem = bridge.removeHub("hub-b");
    expect(stopKeepAlive).toHaveBeenCalledTimes(1);
    removeGate.resolve();
    await pRem;
    expect(stopKeepAlive).toHaveBeenCalledTimes(1);
    off();
  });

  it("初始化、getHubState 与 stream_lagged 对账时同步刷新 Android 保活并清理 Activity 重建遗留服务", async () => {
    const { bridge: androidBridge, startKeepAlive, stopKeepAlive } = createKeepAliveMockBridge();
    win.MeshAndroidBridge = androidBridge;

    let emitEvent: ((ev: { payload: BridgeEvent }) => void) | null = null;
    tauriMocks.listen.mockImplementation(
      async (_name: string, cb: (ev: { payload: BridgeEvent }) => void) => {
        emitEvent = cb;
        return () => undefined;
      },
    );

    const connected = (hubId: string, name: string) => ({
      state: "connected" as const,
      server: {
        node_id: hubId,
        name,
        version: "0.7.5",
        platform: "macos",
        data_dir: "/tmp",
        log_path: "",
      },
      latestSeq: 5,
      latencyMs: 2,
      via: "lan" as const,
    });

    // 1. 初始化对账：当前无任何在线 Hub，立即调用 stopKeepAlive 清理重建残留僵尸前台服务。
    let hubStateReply: ReturnType<typeof connected> | { state: "disconnected"; reason: null } = {
      state: "disconnected",
      reason: null,
    };
    tauriMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mesh_list_hubs") {
        return [
          {
            hubId: "hub-a",
            name: "主机 A",
            lanUrls: [],
            relayUrl: null,
            networkMode: "auto",
          },
        ];
      }
      if (cmd === "mesh_hub_state") return hubStateReply;
      return undefined;
    });

    const bridge = createTauriBridge();
    const off = bridge.subscribe(() => undefined);
    await vi.waitFor(() => {
      expect(stopKeepAlive).toHaveBeenCalledTimes(1);
    });

    // 2. getHubState 返回已连接时，同步点亮保活通知。
    hubStateReply = connected("hub-a", "主机 A");
    await bridge.getHubState("hub-a");
    expect(startKeepAlive).toHaveBeenLastCalledWith("MeshAgent", "已连接 主机 A");

    // 3. 收到 stream_lagged 时全量对账，若所有 Hub 已断开则立刻停服。
    hubStateReply = { state: "disconnected", reason: null };
    emitEvent!({ payload: { kind: "stream_lagged" } });
    await vi.waitFor(() => {
      expect(stopKeepAlive).toHaveBeenCalledTimes(2);
    });
    off();
  });
});
