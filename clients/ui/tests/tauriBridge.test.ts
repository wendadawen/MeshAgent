// Tauri 通信桥冷启动监听就绪守卫（P1-E2）与主动断连/移除 Hub 同步 Android 保活（P1-E3）回归测试。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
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

interface MockAndroidHost {
  requestCameraPermission: ReturnType<typeof vi.fn>;
  startKeepAlive: ReturnType<typeof vi.fn>;
  stopKeepAlive: ReturnType<typeof vi.fn>;
}

interface TestAndroidWindow extends Window {
  MeshAndroidHost?: MockAndroidHost;
}

describe("tauri bridge 监听守卫与 Android 保活同步", () => {
  const win = window as TestAndroidWindow;

  beforeEach(() => {
    tauriMocks.invoke.mockReset();
    tauriMocks.listen.mockReset();
    delete win.MeshAndroidHost;
  });

  afterEach(() => {
    delete win.MeshAndroidHost;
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
    const startKeepAlive = vi.fn();
    const stopKeepAlive = vi.fn();
    win.MeshAndroidHost = {
      requestCameraPermission: vi.fn(),
      startKeepAlive,
      stopKeepAlive,
    };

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
});
