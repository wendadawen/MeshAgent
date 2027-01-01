// 桥接层（Tauri / Android 原生 / Mock）、HostResume、linkRouter 与错误归一化回归测试。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  copyAndroidText,
  createAndroidKeepAliveTracker,
  getAndroidDeviceModel,
  hasAndroidBridge,
  installAndroidLocalApk,
  registerAndroidBackHandler,
  requestAndroidCamera,
  requestAndroidIgnoreBatteryOptimizations,
  saveAndroidFile,
  type AndroidWebMessageBridge,
  type AndroidWebMessageEvent,
} from "../src/bridge/androidNative";
import {
  localHostError,
  registerHostResume,
  type DesktopBrowserBridge,
} from "../src/bridge/interface";
import { createMockBridge } from "../src/bridge/mock";
import { createMockHub, mockHistoryPage } from "../src/bridge/mockHub";
import { ERROR_MESSAGES } from "../src/protocol";
import { errorText, reportError } from "../src/state/errors";
import { useMesh } from "../src/state/store";
import { testConnectedState } from "./fixtures/bridge";
import { deferred, resetMeshState, testEnvelope, testSession } from "./fixtures/domain";

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: tauriMocks.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: tauriMocks.listen }));

import { createElectronBridge } from "../src/bridge/electron";
import { createTauriBridge } from "../src/bridge/tauri";

type TestBridgeWin = Window & {
  MeshAndroidBridge?: AndroidWebMessageBridge;
  __meshHandleBack?: () => boolean;
};

type AndroidReply = { ok: true; value: unknown } | { ok: false; error: string } | null;

function mountMockAndroidBridge(
  handler: (req: { id: number; method: string; args: Record<string, unknown> }) => AndroidReply,
  opts: { asyncReply?: boolean; throwOnRemove?: boolean } = {},
) {
  const listeners = new Set<(event: AndroidWebMessageEvent) => void>();
  const calls: Array<{ id: number; method: string; args: Record<string, unknown> }> = [];
  const notices: Array<{ method: string; args: Record<string, unknown> }> = [];
  const bridge: AndroidWebMessageBridge = {
    addEventListener(_type, fn) {
      listeners.add(fn);
    },
    removeEventListener(_type, fn) {
      if (opts.throwOnRemove) throw new Error("remove failed");
      listeners.delete(fn);
    },
    postMessage(raw: string) {
      const req = JSON.parse(raw) as { id: number; method: string; args: Record<string, unknown> };
      calls.push(req);
      if (req.id <= 0) {
        notices.push({ method: req.method, args: req.args });
        return;
      }
      const reply = handler(req);
      if (!reply) return;
      const emit = () => {
        const event: AndroidWebMessageEvent = { data: JSON.stringify({ id: req.id, ...reply }) };
        for (const fn of [...listeners]) fn(event);
      };
      if (opts.asyncReply) queueMicrotask(emit);
      else emit();
    },
  };
  (window as TestBridgeWin).MeshAndroidBridge = bridge;
  return { bridge, calls, notices };
}

beforeEach(() => {
  tauriMocks.invoke.mockReset();
  tauriMocks.listen.mockReset();
  delete (window as TestBridgeWin).MeshAndroidBridge;
  delete (window as TestBridgeWin).__meshHandleBack;
  resetMeshState({
    hubId: "h1",
    connection: testConnectedState("h1", "H1"),
    sessions: [testSession({ id: "s1", cwd: "C:\\repo" })],
    activeId: "s1",
    mode: "chat",
    narrowView: "chat",
  });
});

afterEach(() => {
  delete (window as TestBridgeWin).MeshAndroidBridge;
  delete (window as TestBridgeWin).__meshHandleBack;
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("Tauri 桥接错误处理、订阅就绪与平台适配", () => {
  it("本地命令统一包装为 localHostError，不被 SILENT 吞错且拒绝未知 code 透传", async () => {
    const bridge = createTauriBridge();

    tauriMocks.invoke.mockRejectedValueOnce({ code: "timeout", detail: "timed out" });
    await expect(bridge.updateHubNetwork("h1", { networkMode: "auto" })).rejects.toMatchObject({
      localHost: true,
      code: "timeout",
    });

    // Tauri 移动端不支持本机 Hub，直接拒绝并包装为 localHostError
    await expect(bridge.startLocalHub()).rejects.toMatchObject({
      localHost: true,
    });

    // Electron 桌面端本地命令同样经 localHostError 统一包装
    const elInvoke = vi.fn();
    (window as Window & { __MESH_ELECTRON__?: unknown }).__MESH_ELECTRON__ = {
      platform: "macos",
      invoke: elInvoke,
      onBridgeEvent: () => () => undefined,
      onHostResume: () => () => undefined,
      window: { isFullScreen: async () => false, onFullScreenChange: () => () => undefined },
      browser: {} as DesktopBrowserBridge,
    };
    const elBridge = createElectronBridge();
    try {
      elInvoke.mockRejectedValueOnce({ code: "transport", detail: "boom" });
      await expect(elBridge.startLocalHub()).rejects.toMatchObject({
        localHost: true,
        code: "transport",
      });
      elInvoke.mockRejectedValueOnce({ code: "disconnected", detail: "lost" });
      await expect(elBridge.openWorkspaceEditor?.("h1", "s1", "a.ts")).rejects.toMatchObject({
        localHost: true,
        code: "disconnected",
      });
      elInvoke.mockRejectedValueOnce({ code: "storage", detail: "disk full" });
      useMesh.setState({ toasts: [] });
      const saveErr = await elBridge.saveFile!({
        fileName: "a.txt",
        mimeType: "text/plain",
        chunks: (async function* () {
          yield "YQ==";
        })(),
      }).catch((err: unknown) => err);
      reportError(saveErr);
      expect(useMesh.getState().toasts[0]?.text).toBe("保存文件失败");
      expect(errorText(saveErr)).not.toContain("Hub");
    } finally {
      delete (window as Window & { __MESH_ELECTRON__?: unknown }).__MESH_ELECTRON__;
    }

    // 检查更新失败弹本地提示而不误报 Hub 错误
    tauriMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mesh_update_check") throw { code: "transport", detail: "mirror unreachable" };
      return undefined;
    });
    const checkErr = await bridge.checkUpdate().catch((err: unknown) => err);
    reportError(checkErr);
    expect(useMesh.getState().toasts.at(-1)?.text).toBe("检查更新失败");

    // 未知 code 的 localHost 对象被规范为 unknown 并保留 message
    tauriMocks.invoke.mockReset();
    tauriMocks.invoke.mockRejectedValueOnce({
      localHost: true,
      code: "bogus_code",
      detail: "",
      message: "real reason",
    });
    const bogusErr = await bridge.getUpdateState().catch((err: unknown) => err);
    expect(bogusErr).toMatchObject({ localHost: true, code: "unknown" });
    expect((bogusErr as { code: string }).code in ERROR_MESSAGES).toBe(true);
    expect((bogusErr as { detail: string }).detail).toContain("real reason");
  });

  it("iOS openExternal 不因 window.open 返回 null 误报弹窗被拦截", async () => {
    const origUa = navigator.userAgent;
    Object.defineProperty(navigator, "userAgent", {
      configurable: true,
      value: "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)",
    });
    const openSpy = vi.spyOn(window, "open").mockReturnValue(null);
    try {
      const bridge = createTauriBridge();
      await expect(bridge.openExternal("https://example.com")).resolves.toBeUndefined();
      expect(openSpy).toHaveBeenCalledWith("https://example.com/", "_blank", "noopener,noreferrer");
    } finally {
      Object.defineProperty(navigator, "userAgent", { configurable: true, value: origUa });
    }
  });

  it("listen() 瞬时失败拒放行；StrictMode 双订阅等待 Pass-2；list_hubs 首次失败不锁定保活对账", async () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    tauriMocks.listen.mockRejectedValue(new Error("listen failed"));
    const failBridge = createTauriBridge();
    failBridge.subscribe(() => undefined);
    await expect(failBridge.connect("h1")).rejects.toMatchObject({ localHost: true });
    await expect(failBridge.takePendingNotification()).rejects.toMatchObject({ localHost: true });
    await expect(failBridge.checkUpdate()).rejects.toMatchObject({ localHost: true });
    expect(tauriMocks.invoke).not.toHaveBeenCalled();
    expect(errSpy).toHaveBeenCalled();

    // 首次 listen() 失败后恢复正常，awaitListenerReady 主动重试成功不再重抛旧错误
    tauriMocks.listen.mockReset();
    tauriMocks.listen.mockResolvedValueOnce(() => undefined);
    tauriMocks.invoke.mockResolvedValueOnce(null);
    await expect(failBridge.takePendingNotification()).resolves.toBeNull();
    expect(tauriMocks.listen).toHaveBeenCalledTimes(1);

    // StrictMode 双订阅下 connect 等待活跃 Pass-2 listen 就绪
    const l1 = deferred<() => void>();
    const l2 = deferred<() => void>();
    const order: string[] = [];
    tauriMocks.listen.mockReturnValueOnce(l1.promise).mockReturnValueOnce(l2.promise);
    tauriMocks.invoke.mockImplementation(async (cmd: string) => {
      order.push(`invoke:${cmd}`);
    });
    const strictBridge = createTauriBridge();
    const un1 = strictBridge.subscribe(() => undefined);
    const connectPromise = strictBridge.connect("h1");
    un1();
    strictBridge.subscribe(() => undefined);
    l1.resolve(() => order.push("unlisten1"));
    await Promise.resolve();
    await Promise.resolve();
    expect(order).not.toContain("invoke:mesh_connect");
    l2.resolve(() => undefined);
    await connectPromise;
    expect(order).toContain("invoke:mesh_connect");

    // mesh_list_hubs 首次失败不锁定 initialKeepAliveReconciled
    tauriMocks.invoke.mockReset();
    tauriMocks.listen.mockReset();
    (window as TestBridgeWin).MeshAndroidBridge = { postMessage: vi.fn() };
    tauriMocks.listen.mockResolvedValue(() => undefined);
    tauriMocks.invoke.mockRejectedValueOnce(new Error("temp fail"));
    const keepAliveBridge = createTauriBridge();
    const offA = keepAliveBridge.subscribe(() => undefined);
    await Promise.resolve();
    await Promise.resolve();
    offA();

    tauriMocks.invoke.mockResolvedValueOnce([]);
    keepAliveBridge.subscribe(() => undefined);
    await Promise.resolve();
    await Promise.resolve();
    expect(
      tauriMocks.invoke.mock.calls.filter((c) => c[0] === "mesh_list_hubs").length,
    ).toBeGreaterThanOrEqual(2);
  });
});

describe("Android 原生桥与 HostResume 回归", () => {
  it("电池优化走请求通道不吞返回值，openExternal 与桥接超时不误报 Hub 错误或被静默", async () => {
    vi.useFakeTimers();
    const { calls } = mountMockAndroidBridge((req) => {
      if (req.method === "requestIgnoreBatteryOptimizations") return { ok: true, value: false };
      if (req.method === "openExternal") return { ok: true, value: false };
      if (req.method === "installLocalApk") return null;
      return { ok: false, error: "原生能力失败" };
    });

    expect(await requestAndroidIgnoreBatteryOptimizations()).toBe(false);
    expect(calls[0]?.id).toBeGreaterThan(0);

    const tauriBridge = createTauriBridge();
    const openErr = await tauriBridge.openExternal("https://example.com").catch((e: unknown) => e);
    expect(errorText(openErr)).toBe("无法打开外部链接");
    expect(errorText(openErr)).not.toContain("更新 Hub");

    const batteryErr = await tauriBridge
      .requestIgnoreBatteryOptimizations()
      .catch((e: unknown) => e);
    expect(errorText(batteryErr)).toBe("无法打开电池优化设置");

    const apkPromise = installAndroidLocalApk("/tmp/app.apk").catch((err: unknown) => err);
    await vi.advanceTimersByTimeAsync(30_001);
    reportError(await apkPromise);
    expect(useMesh.getState().toasts).toHaveLength(1);
    expect(useMesh.getState().toasts[0]?.text).toBe("本地设备响应超时");

    // 普通 Hub 超时保持静默，本地桥接失败按自定义文案展示
    useMesh.setState({ toasts: [] });
    reportError({ code: "timeout", detail: "hub rpc timeout" });
    expect(useMesh.getState().toasts).toHaveLength(0);
    reportError(localHostError("写入失败", "保存文件失败"));
    expect(useMesh.getState().toasts[0]?.text).toBe("保存文件失败");
  });

  it("registerAndroidBackHandler 栈式维护，支持乱序注销与弹栈恢复", () => {
    const win = window as TestBridgeWin;
    const h1 = vi.fn(() => true);
    const h2 = vi.fn(() => true);
    const off1 = registerAndroidBackHandler(h1);
    const off2 = registerAndroidBackHandler(h2);

    expect(win.__meshHandleBack?.()).toBe(true);
    expect(h2).toHaveBeenCalledTimes(1);
    expect(h1).not.toHaveBeenCalled();

    off1();
    expect(win.__meshHandleBack?.()).toBe(true);
    expect(h2).toHaveBeenCalledTimes(2);
    off2();
    expect(win.__meshHandleBack).toBeUndefined();

    const offA = registerAndroidBackHandler(h1);
    const offB = registerAndroidBackHandler(h2);
    offB();
    expect(win.__meshHandleBack?.()).toBe(true);
    expect(h1).toHaveBeenCalledTimes(1);
    offA();
  });

  it("saveAndroidFile 拒收空 token 与非法分片回包，并对空白 finish 名称回退 fileName", async () => {
    const oneChunk = async function* () {
      yield "YQ==";
    };

    mountMockAndroidBridge(
      (req) =>
        req.method === "beginSaveFile" ? { ok: true, value: "ok:" } : { ok: true, value: "" },
      { asyncReply: true },
    );
    await expect(
      saveAndroidFile({ fileName: "a.txt", mimeType: "text/plain", chunks: oneChunk() }),
    ).rejects.toMatchObject({ localHost: true });

    const { notices } = mountMockAndroidBridge(
      (req) => {
        if (req.method === "beginSaveFile") return { ok: true, value: "ok:tok-1" };
        if (req.method === "writeSaveFileChunk") return { ok: true, value: null };
        return { ok: true, value: "ok:a.txt" };
      },
      { asyncReply: true },
    );
    await expect(
      saveAndroidFile({ fileName: "a.txt", mimeType: "text/plain", chunks: oneChunk() }),
    ).rejects.toMatchObject({ localHost: true });
    expect(notices.some((n) => n.method === "abortSaveFile")).toBe(true);

    mountMockAndroidBridge(
      (req) => {
        if (req.method === "beginSaveFile") return { ok: true, value: "ok:tok-2" };
        if (req.method === "finishSaveFile") return { ok: true, value: "ok:   " };
        return { ok: true, value: "ok:" };
      },
      { asyncReply: true },
    );
    async function* empty() {
      // 无分片
    }
    await expect(
      saveAndroidFile({ fileName: "report.pdf", mimeType: "application/pdf", chunks: empty() }),
    ).resolves.toBe("report.pdf");
  });

  it("keepAliveTracker 仅在发送成功写缓存、stopKeepAlive 抛错后清空缓存；切桥失效型号缓存并释放挂起相机", async () => {
    const win = window as TestBridgeWin;
    let failStart = true;
    let failStop = true;
    const methods: string[] = [];
    win.MeshAndroidBridge = {
      postMessage(raw: string) {
        const { method } = JSON.parse(raw) as { method: string };
        if (method === "startKeepAlive" && failStart) {
          failStart = false;
          throw new Error("channel busy");
        }
        methods.push(method);
        if (method === "stopKeepAlive" && failStop) {
          failStop = false;
          throw new Error("stop failed");
        }
      },
    };
    const tracker = createAndroidKeepAliveTracker();
    const conn = testConnectedState("h1", "主机A");
    tracker.onState("h1", conn);
    expect(methods).toEqual([]);
    tracker.onState("h1", conn);
    tracker.removeHub("h1");
    tracker.onState("h1", conn);
    expect(methods).toEqual(["startKeepAlive", "stopKeepAlive", "startKeepAlive"]);

    // detachCurrentBridge 容错 removeEventListener，切桥失效型号缓存，copyAndroidText 失败返回 null
    mountMockAndroidBridge(
      (req) =>
        req.method === "deviceModel"
          ? { ok: true, value: "Model-A" }
          : { ok: false, error: "fail" },
      { asyncReply: true, throwOnRemove: true },
    );
    await expect(getAndroidDeviceModel()).resolves.toBe("Model-A");
    await expect(copyAndroidText("x")).resolves.toBeNull();

    mountMockAndroidBridge(
      (req) =>
        req.method === "deviceModel" ? { ok: true, value: "Model-B" } : { ok: true, value: true },
      { asyncReply: true },
    );
    await expect(getAndroidDeviceModel()).resolves.toBe("Model-B");

    // 移除原生桥后 hasAndroidBridge 立即 detach 并结束挂起相机请求
    win.MeshAndroidBridge = { postMessage: vi.fn() };
    const camPromise = requestAndroidCamera();
    delete win.MeshAndroidBridge;
    expect(hasAndroidBridge()).toBe(false);
    expect(await camPromise).toBe(false);
  });

  it("registerHostResume 处理系统时钟回拨（elapsed < 0）不挂死节流窗口", () => {
    let now = 10_000;
    vi.spyOn(Date, "now").mockImplementation(() => now);
    const handler = vi.fn();
    const off = registerHostResume(handler);
    try {
      window.dispatchEvent(new Event("mesh-host-resume"));
      expect(handler).toHaveBeenCalledTimes(1);
      now -= 3_600_000;
      window.dispatchEvent(new Event("mesh-host-resume"));
      expect(handler).toHaveBeenCalledTimes(2);
    } finally {
      off();
    }
  });
});

describe("Mock 桥接契约与安全边界", () => {
  it("mockHub 校验 relayUrl/limit<=0、隔离监听器异常，并满足会话/文件/配对/外链安全契约", async () => {
    const onChange = vi.fn();
    const hub = createMockHub(onChange);
    hub.pairHub("ma1-test");
    expect(() => hub.updateHubNetwork("mock-hub", { relayUrl: "javascript:alert(1)" })).toThrow();
    hub.updateHubNetwork("mock-hub", { networkMode: "relay_only" });
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(
      mockHistoryPage([testEnvelope(1, "s1", { type: "text_delta", text: "a" })], "s1", null, 0),
    ).toEqual({ events: [], has_more: false });

    const bridge = createMockBridge();
    await bridge.connect("mock");
    const calls: string[] = [];
    const off1 = bridge.subscribe(() => {
      calls.push("bad");
      bridge.subscribe(() => calls.push("late"));
      throw new Error("boom");
    });
    const off2 = bridge.subscribe(() => calls.push("ok"));
    await bridge.disconnect("mock");
    expect(calls).toEqual(["bad", "ok"]);
    off1();
    off2();

    await bridge.connect("mock");
    const list = await bridge.invoke("mock", {
      type: "list_sessions",
      include_archived: true,
    });
    const sid =
      list.type === "sessions" ? list.sessions.find((s) => !s.archived && !s.parent_id)?.id : null;
    if (!sid) throw new Error("缺少默认活跃会话");

    expect(
      (await bridge.invoke("mock", { type: "rename_session", session_id: sid, title: "New" })).type,
    ).toBe("session");
    expect(
      (
        await bridge.invoke("mock", {
          type: "set_session_permission",
          session_id: sid,
          permission: "auto",
        })
      ).type,
    ).toBe("session");
    expect(
      (await bridge.invoke("mock", { type: "pin_session", session_id: sid, pinned: true })).type,
    ).toBe("session");
    await expect(
      bridge.invoke("mock", { type: "pin_session", session_id: "missing", pinned: true }),
    ).rejects.toMatchObject({ code: "not_found" });
    await expect(
      bridge.invoke("mock", { type: "workspace_read_file", session_id: sid, path: "nope.txt" }),
    ).rejects.toMatchObject({ code: "path_not_found" });

    await bridge.invoke("mock", { type: "archive_session", session_id: sid, archived: true });
    await expect(
      bridge.invoke("mock", { type: "sleep_session", session_id: sid }),
    ).rejects.toMatchObject({ code: "session_archived" });
    await expect(bridge.openExternal("javascript:alert(1)")).rejects.toMatchObject({
      localHost: true,
      code: "invalid_input",
    });

    const paired = await bridge.pairHub("ma1-mock-first");
    expect(paired.hubId).toBeTruthy();
    const createdCode = await bridge.invoke("mock", { type: "create_pairing_code" });
    expect(createdCode.type).toBe("pairing_code");
    if (createdCode.type === "pairing_code") {
      const redeemed = await bridge.invoke("mock", {
        type: "redeem_pairing_code",
        code: createdCode.code,
        link_name: "Test",
      });
      expect(redeemed.type).toBe("paired");
    }
  });

  it("连续两次 promote_queued_message 不丢弃首条插队消息", async () => {
    const bridge = createMockBridge();
    const seenUserTexts: string[] = [];
    bridge.subscribe((ev) => {
      if (ev.kind === "envelope_batch") {
        for (const env of ev.envelopes) {
          if (env.event.type === "user_message") seenUserTexts.push(env.event.text);
        }
      }
    });
    await bridge.connect("mock");
    const created = await bridge.invoke("mock", {
      type: "create_session",
      provider: "codex",
      cwd: null,
      title: "promote-test",
      permission: "auto",
      model: null,
      effort: null,
      fast: false,
      thinking: false,
    });
    if (created.type !== "session") throw new Error("expected session");
    const sid = created.id;
    await bridge.invoke("mock", {
      type: "send_message",
      session_id: sid,
      text: "initial",
      images: [],
      steer: false,
    });
    const q1 = await bridge.invoke("mock", {
      type: "send_message",
      session_id: sid,
      text: "promoted-1",
      images: [],
      steer: false,
    });
    const q2 = await bridge.invoke("mock", {
      type: "send_message",
      session_id: sid,
      text: "promoted-2",
      images: [],
      steer: false,
    });
    if (q1.type !== "message_accepted" || !q1.queued) throw new Error("expected q1");
    if (q2.type !== "message_accepted" || !q2.queued) throw new Error("expected q2");
    const page = await bridge.invoke("mock", { type: "get_session", session_id: sid, limit: 10 });
    if (page.type !== "session_detail") throw new Error("未收到会话详情");
    const [first, second] = page.queue;
    if (!first || !second) throw new Error("两条排队消息未完整返回");
    expect([first.text, second.text]).toEqual(["promoted-1", "promoted-2"]);
    await bridge.invoke("mock", {
      type: "promote_queued_message",
      session_id: sid,
      queue_id: first.id,
    });
    await bridge.invoke("mock", {
      type: "promote_queued_message",
      session_id: sid,
      queue_id: second.id,
    });
    await vi.waitFor(
      () => {
        expect(seenUserTexts).toContain("promoted-1");
        expect(seenUserTexts).toContain("promoted-2");
      },
      { timeout: 1000 },
    );
  });
});
