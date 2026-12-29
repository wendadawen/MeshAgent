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

import { createElectronBridge } from "../src/bridge/electron";
import { createMockBridge } from "../src/bridge/mock";
import { createTauriBridge } from "../src/bridge/tauri";
import { testConnectedState, testServerInfo } from "./fixtures/bridge";
import { deferred } from "./fixtures/domain";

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
      connection: testConnectedState(hubId, name, {
        server: testServerInfo(hubId, name, { version: "0.7.2", data_dir: "/tmp", log_path: "" }),
      }),
    });

    emitEvent!({ payload: makeConnected("hub-a", "主机 A") });
    emitEvent!({ payload: makeConnected("hub-b", "主机 B") });
    expect(startKeepAlive).toHaveBeenLastCalledWith("MeshAgent", "已连接 主机 A 等 2 台 Hub");

    // 主动断开 hub-a：RPC 成功前保持原保活服务不误杀；回包成功后立即更新为仅剩主机 B。
    const pDisc = bridge.disconnect("hub-a");
    expect(startKeepAlive).toHaveBeenLastCalledWith("MeshAgent", "已连接 主机 A 等 2 台 Hub");
    expect(stopKeepAlive).not.toHaveBeenCalled();
    disconnectGate.resolve();
    await pDisc;
    expect(startKeepAlive).toHaveBeenLastCalledWith("MeshAgent", "已连接 主机 B");
    expect(stopKeepAlive).not.toHaveBeenCalled();

    // 主动移除最后一台 hub-b：RPC 成功后再停止保活服务。
    const pRem = bridge.removeHub("hub-b");
    expect(stopKeepAlive).not.toHaveBeenCalled();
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

    const connected = (hubId: string, name: string) =>
      testConnectedState(hubId, name, {
        server: testServerInfo(hubId, name, { version: "0.7.5", data_dir: "/tmp", log_path: "" }),
        latestSeq: 5,
        latencyMs: 2,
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

    // 2. getHubState 返回已连接时点亮保活；随后掉入 reconnecting 立即刷新为「正在连接 Hub…」而非残留「已连接」
    hubStateReply = connected("hub-a", "主机 A");
    await bridge.getHubState("hub-a");
    expect(startKeepAlive).toHaveBeenLastCalledWith("MeshAgent", "已连接 主机 A");

    emitEvent!({
      payload: {
        kind: "state_changed",
        hubId: "hub-a",
        connection: { state: "reconnecting", attempt: 1 },
      },
    });
    expect(startKeepAlive).toHaveBeenLastCalledWith("MeshAgent", "正在连接 Hub…");

    // 3. 收到 stream_lagged 时全量对账，若所有 Hub 已断开则立刻停服。
    hubStateReply = { state: "disconnected", reason: null };
    emitEvent!({ payload: { kind: "stream_lagged" } });
    await vi.waitFor(() => {
      expect(stopKeepAlive).toHaveBeenCalledTimes(2);
    });
    off();
  });

  it("connecting/reconnecting 保留保活不杀前台服务，取消全部订阅后复位 initialKeepAliveReconciled", async () => {
    const { bridge: androidBridge, startKeepAlive, stopKeepAlive } = createKeepAliveMockBridge();
    win.MeshAndroidBridge = androidBridge;
    tauriMocks.listen.mockImplementation(async () => () => undefined);
    tauriMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mesh_list_hubs") {
        return [
          { hubId: "hub-a", name: "主机 A", lanUrls: [], relayUrl: null, networkMode: "auto" },
        ];
      }
      if (cmd === "mesh_hub_state") return { state: "reconnecting", attempt: 2 };
      return undefined;
    });

    const bridge = createTauriBridge();
    const off1 = bridge.subscribe(() => undefined);
    await vi.waitFor(() => {
      expect(startKeepAlive).toHaveBeenCalledWith("MeshAgent", "正在连接 Hub…");
    });
    expect(stopKeepAlive).not.toHaveBeenCalled();
    off1();

    // 重新订阅后再次触发初始化保活对账
    const off2 = bridge.subscribe(() => undefined);
    await vi.waitFor(() => {
      expect(
        tauriMocks.invoke.mock.calls.filter((c) => c[0] === "mesh_list_hubs").length,
      ).toBeGreaterThanOrEqual(2);
    });
    off2();
  });

  it("桌面 saveFile 在分片写入取消时主动调 mesh_abort_save_file；finish 已落盘后不再误抛或无效 abort", async () => {
    const bridge = createTauriBridge();
    const ctrl1 = new AbortController();
    tauriMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mesh_begin_save_file") return 7;
      if (cmd === "mesh_write_save_file_chunk") {
        ctrl1.abort();
        return undefined;
      }
      return "done.bin";
    });
    async function* oneChunk() {
      yield "AAEC";
    }
    await expect(
      bridge.saveFile!({
        fileName: "a.bin",
        mimeType: "application/octet-stream",
        chunks: oneChunk(),
        signal: ctrl1.signal,
      }),
    ).rejects.toBeTruthy();
    expect(tauriMocks.invoke).toHaveBeenCalledWith("mesh_abort_save_file", { token: 7 });
    expect(tauriMocks.invoke).not.toHaveBeenCalledWith("mesh_finish_save_file", { token: 7 });

    const elInvoke = vi.fn(async (cmd: string) => {
      if (cmd === "mesh_begin_save_file") return 9;
      if (cmd === "mesh_finish_save_file") {
        ctrl2.abort();
        return "b.bin";
      }
      return undefined;
    });
    const ctrl2 = new AbortController();
    const noopAsync = async () => undefined;
    (window as unknown as { __MESH_ELECTRON__?: unknown }).__MESH_ELECTRON__ = {
      platform: "macos",
      invoke: elInvoke,
      onBridgeEvent: () => () => undefined,
      onHostResume: () => () => undefined,
      window: { isFullScreen: async () => false, onFullScreenChange: () => () => undefined },
      browser: {
        getState: async () => ({ tabs: [], activeId: null, visible: false }),
        subscribe: () => () => undefined,
        setBounds: () => undefined,
        setVisible: () => undefined,
        createTab: async () => "",
        closeTab: noopAsync,
        activateTab: noopAsync,
        navigate: noopAsync,
        navAction: noopAsync,
        toggleDevTools: noopAsync,
        closeAllTabs: noopAsync,
      },
    };
    const elBridge = createElectronBridge();
    try {
      await expect(
        elBridge.saveFile!({
          fileName: "b.bin",
          mimeType: "application/octet-stream",
          chunks: oneChunk(),
          signal: ctrl2.signal,
        }),
      ).resolves.toBe("b.bin");
      expect(elInvoke).not.toHaveBeenCalledWith("mesh_abort_save_file", { token: 9 });
    } finally {
      delete (window as unknown as { __MESH_ELECTRON__?: unknown }).__MESH_ELECTRON__;
    }
  });

  it("Electron canAutoUpdate 仅在 macOS 为 true；Mock 排除触控 iPadOS 误判为 macOS", async () => {
    const noopAsync = async () => undefined;
    const browser = {
      getState: async () => ({ tabs: [], activeId: null, visible: false }),
      subscribe: () => () => undefined,
      setBounds: () => undefined,
      setVisible: () => undefined,
      createTab: async () => "",
      closeTab: noopAsync,
      activateTab: noopAsync,
      navigate: noopAsync,
      navAction: noopAsync,
      toggleDevTools: noopAsync,
      closeAllTabs: noopAsync,
    };
    const hostWin = window as unknown as { __MESH_ELECTRON__?: unknown };
    try {
      for (const [platform, expected] of [
        ["macos", true],
        ["windows", false],
        ["linux", false],
      ] as const) {
        hostWin.__MESH_ELECTRON__ = {
          platform,
          invoke: noopAsync,
          onBridgeEvent: () => () => undefined,
          onHostResume: () => () => undefined,
          window: { isFullScreen: async () => false, onFullScreenChange: () => () => undefined },
          browser,
        };
        expect(createElectronBridge().capabilities.canAutoUpdate).toBe(expected);
      }

      // Electron onHostResume 走统一 300ms 节流；saveFile 取消时保留原始取消异常；Tauri openWorkspaceEditor 透传 line
      vi.useFakeTimers();
      let fireHostResume: (() => void) | undefined;
      const offHostSpy = vi.fn();
      const onHostResumeSpy = vi.fn((cb: () => void) => {
        fireHostResume = cb;
        return offHostSpy;
      });
      const elInvoke = vi.fn(async (cmd: string) => {
        if (cmd === "mesh_begin_save_file") return 12;
        if (cmd === "mesh_write_save_file_chunk") {
          ctrl.abort(cancelReason);
          return undefined;
        }
        return undefined;
      });
      const cancelReason = new DOMException("user-cancel", "AbortError");
      const ctrl = new AbortController();
      hostWin.__MESH_ELECTRON__ = {
        platform: "macos",
        invoke: elInvoke,
        onBridgeEvent: () => () => undefined,
        onHostResume: onHostResumeSpy,
        window: { isFullScreen: async () => false, onFullScreenChange: () => () => undefined },
        browser,
      };
      const el = createElectronBridge();
      const resumedA = vi.fn();
      const resumedB = vi.fn();
      const offA = el.onHostResume(resumedA);
      const offB = el.onHostResume(resumedB);
      expect(onHostResumeSpy).toHaveBeenCalledTimes(1);
      fireHostResume?.();
      vi.advanceTimersByTime(350);
      expect(resumedA).toHaveBeenCalledTimes(1);
      expect(resumedB).toHaveBeenCalledTimes(1);
      offA();
      expect(offHostSpy).not.toHaveBeenCalled();
      offA(); // 重复取消订阅不破坏引用计数
      expect(offHostSpy).not.toHaveBeenCalled();
      offB();
      expect(offHostSpy).toHaveBeenCalledTimes(1);
      async function* oneChunk() {
        yield "AAEC";
      }
      await expect(
        el.saveFile!({
          fileName: "c.bin",
          mimeType: "application/octet-stream",
          chunks: oneChunk(),
          signal: ctrl.signal,
        }),
      ).rejects.toBe(cancelReason);
      vi.useRealTimers();

      elInvoke.mockClear();
      await el.openWorkspaceEditor?.("hub-a", "s1", "a.ts", 0);
      await el.openWorkspaceEditor?.("hub-a", "s1", "a.ts", 1.5);
      await el.openWorkspaceEditor?.("hub-a", "s1", "a.ts", 0x1_0000_0000);
      expect(elInvoke).toHaveBeenLastCalledWith("mesh_open_workspace_editor", {
        hubId: "hub-a",
        sessionId: "s1",
        filePath: "a.ts",
      });

      tauriMocks.invoke.mockClear();
      tauriMocks.invoke.mockResolvedValue(undefined);
      await createTauriBridge().openWorkspaceEditor?.("hub-a", "s1", "src/main.rs", 0);
      expect(tauriMocks.invoke).toHaveBeenLastCalledWith("mesh_open_workspace_editor", {
        hubId: "hub-a",
        sessionId: "s1",
        filePath: "src/main.rs",
      });
      await createTauriBridge().openWorkspaceEditor?.("hub-a", "s1", "src/main.rs", 42);
      expect(tauriMocks.invoke).toHaveBeenLastCalledWith("mesh_open_workspace_editor", {
        hubId: "hub-a",
        sessionId: "s1",
        filePath: "src/main.rs",
        line: 42,
      });
    } finally {
      vi.useRealTimers();
      delete hostWin.__MESH_ELECTRON__;
    }

    const uaDesc = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    const tpDesc = Object.getOwnPropertyDescriptor(navigator, "maxTouchPoints");
    try {
      Object.defineProperty(navigator, "userAgent", {
        configurable: true,
        value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)",
      });
      Object.defineProperty(navigator, "maxTouchPoints", { configurable: true, value: 5 });
      expect(createMockBridge().capabilities.platform).toBe("web");
      Object.defineProperty(navigator, "maxTouchPoints", { configurable: true, value: 0 });
      expect(createMockBridge().capabilities.platform).toBe("macos");
    } finally {
      if (uaDesc) Object.defineProperty(navigator, "userAgent", uaDesc);
      if (tpDesc) Object.defineProperty(navigator, "maxTouchPoints", tpDesc);
    }
  });
});
