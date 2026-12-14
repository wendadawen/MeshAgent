// Android 原生桥接保活追踪器（防 Activity 重建僵尸前台服务）与切网/前台恢复事件监听单测。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createAndroidKeepAliveTracker, registerHostResume } from "../src/bridge/androidNative";
import type { HubConnectionState } from "../src/bridge/interface";

interface MockAndroidHost {
  requestCameraPermission: ReturnType<typeof vi.fn>;
  startKeepAlive: ReturnType<typeof vi.fn>;
  stopKeepAlive: ReturnType<typeof vi.fn>;
}

interface TestAndroidWindow extends Window {
  MeshAndroidHost?: MockAndroidHost;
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
  };
}

describe("androidNative 保活防僵尸停服与切网唤醒", () => {
  const win = window as TestAndroidWindow;

  beforeEach(() => {
    delete win.MeshAndroidHost;
  });

  afterEach(() => {
    delete win.MeshAndroidHost;
    vi.restoreAllMocks();
  });

  it("Activity 重建后空 tracker 收到 disconnected 或 removeHub 仍立即调用 stopKeepAlive 清理僵尸服务", () => {
    const startKeepAlive = vi.fn();
    const stopKeepAlive = vi.fn();
    win.MeshAndroidHost = {
      requestCameraPermission: vi.fn(),
      startKeepAlive,
      stopKeepAlive,
    };

    const tracker = createAndroidKeepAliveTracker();
    // 重建后 connectedHubs 为空且 lastNotice 为 null，显式 disconnected 不可短路抑制。
    tracker.onEvent({
      kind: "state_changed",
      hubId: "hub-zombie",
      connection: { state: "disconnected", reason: null },
    });
    expect(stopKeepAlive).toHaveBeenCalledTimes(1);

    // 显式 removeHub 也不因 connectedHubs.delete 返回 false 而短路。
    tracker.removeHub("hub-zombie");
    expect(stopKeepAlive).toHaveBeenCalledTimes(2);
    expect(startKeepAlive).not.toHaveBeenCalled();
  });

  it("syncSnapshot 全量对账可在有在线 Hub 时更新文案、无在线 Hub 时立即停服", () => {
    const startKeepAlive = vi.fn();
    const stopKeepAlive = vi.fn();
    win.MeshAndroidHost = {
      requestCameraPermission: vi.fn(),
      startKeepAlive,
      stopKeepAlive,
    };

    const tracker = createAndroidKeepAliveTracker();
    tracker.syncSnapshot([
      ["hub-a", makeConnected("hub-a", "主力 Mac")],
      ["hub-b", { state: "disconnected", reason: null }],
    ]);
    expect(startKeepAlive).toHaveBeenCalledWith("MeshAgent", "已连接 主力 Mac");
    expect(stopKeepAlive).not.toHaveBeenCalled();

    tracker.syncSnapshot([["hub-a", { state: "disconnected", reason: null }]]);
    expect(stopKeepAlive).toHaveBeenCalledTimes(1);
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
});
