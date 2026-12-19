// Android WebMessage 单通道原生桥接（保活防僵尸停服、异步请求回包/超时清理与切网唤醒）单测。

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
  return {
    state: "connected",
    server: {
      node_id: hubId,
      name,
      version: "0.7.5",
      platform: "macos",
      data_dir: "/tmp",
      log_path: "",
    },
    latestSeq: 1,
    latencyMs: 5,
    via: "lan",
    link: null,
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
    await expect(pendingCopy).resolves.toBe(false);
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
