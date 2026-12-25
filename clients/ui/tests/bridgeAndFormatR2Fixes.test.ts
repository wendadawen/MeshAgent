// Fix-R2-E 桥接/错误/更新/格式化专项单测：覆盖 Android 桥接错误分级、时钟回拨、updater configReady 与 relCompact。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  installAndroidLocalApk,
  requestAndroidIgnoreBatteryOptimizations,
  type AndroidWebMessageBridge,
  type AndroidWebMessageEvent,
} from "../src/bridge/androidNative";
import { localHostError, registerHostResume } from "../src/bridge/interface";
import {
  nextRelAgoDelayMs,
  nextRelCompactDelayMs,
  relCompact,
  sliceUtf16Safe,
} from "../src/lib/format";
import { errorText, reportError } from "../src/state/errors";
import { compactTimelineForCache } from "../src/state/offlineCacheCodec";
import { useMesh } from "../src/state/store";
import { EMPTY_TIMELINE, foldEvents } from "../src/state/timeline";
import { initUpdater, useUpdater } from "../src/state/updater";
import { createTestBridge } from "./fixtures/bridge";
import { resetMeshState, testEnvelope } from "./fixtures/domain";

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

interface TestAndroidWindow extends Window {
  MeshAndroidBridge?: AndroidWebMessageBridge;
}

function mountMockAndroidBridge(
  handler: (call: {
    id: number;
    method: string;
    args: Record<string, unknown>;
  }) => { ok: true; value: unknown } | { ok: false; error: string } | null,
) {
  const listeners = new Set<(event: AndroidWebMessageEvent) => void>();
  const calls: Array<{ id: number; method: string; args: Record<string, unknown> }> = [];
  const bridge: AndroidWebMessageBridge = {
    addEventListener(_type, listener) {
      listeners.add(listener);
    },
    removeEventListener(_type, listener) {
      listeners.delete(listener);
    },
    postMessage(raw: string) {
      const call = JSON.parse(raw) as { id: number; method: string; args: Record<string, unknown> };
      calls.push(call);
      if (call.id <= 0) return;
      const reply = handler(call);
      if (!reply) return;
      const payload = JSON.stringify({ id: call.id, ...reply });
      for (const listener of listeners) listener({ data: payload });
    },
  };
  (window as TestAndroidWindow).MeshAndroidBridge = bridge;
  return { bridge, calls };
}

describe("Fix-R2-E 桥接、更新与紧凑时间原语回归", () => {
  beforeEach(() => {
    tauriMocks.invoke.mockReset();
    tauriMocks.listen.mockReset();
    delete (window as TestAndroidWindow).MeshAndroidBridge;
    resetMeshState();
  });

  afterEach(() => {
    delete (window as TestAndroidWindow).MeshAndroidBridge;
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("Android 电池优化走 callBridge<boolean> 不吞返回值，openExternal 与桥接超时不误报 Hub 错误或被静默", async () => {
    vi.useFakeTimers();
    const { calls } = mountMockAndroidBridge((call) => {
      if (call.method === "requestIgnoreBatteryOptimizations") return { ok: true, value: false };
      if (call.method === "openExternal") return { ok: true, value: false };
      if (call.method === "installLocalApk") return null; // 模拟本地桥接超时
      return { ok: false, error: "原生能力失败" };
    });

    // 1. requestAndroidIgnoreBatteryOptimizations 走请求/回包通道，如实返回 false
    expect(await requestAndroidIgnoreBatteryOptimizations()).toBe(false);
    expect(calls[0]?.id).toBeGreaterThan(0);

    // 2. tauri.ts Android openExternal / requestIgnoreBatteryOptimizations 失败不误映射为 unsupported（“请更新 Hub”）
    const tauriBridge = createTauriBridge();
    let openErr: unknown = null;
    try {
      await tauriBridge.openExternal("https://example.com");
    } catch (err) {
      openErr = err;
    }
    expect(errorText(openErr)).toBe("无法打开外部链接");
    expect(errorText(openErr)).not.toContain("更新 Hub");

    let batteryErr: unknown = null;
    try {
      await tauriBridge.requestIgnoreBatteryOptimizations();
    } catch (err) {
      batteryErr = err;
    }
    expect(errorText(batteryErr)).toBe("无法打开电池优化设置");

    // 3. 本地桥接超时带 localHost=true：reportError 如实弹 Toast 而不走 Hub 断线 SILENT 静默
    const apkPromise = installAndroidLocalApk("/tmp/app.apk").catch((err: unknown) => err);
    await vi.advanceTimersByTimeAsync(30_001);
    const timeoutErr = await apkPromise;
    reportError(timeoutErr);
    expect(useMesh.getState().toasts).toHaveLength(1);
    expect(useMesh.getState().toasts[0]?.text).toBe("本地设备响应超时");

    // 对照：普通 Hub 超时仍保持静默，本地桥接失败不再误报“Hub 数据读写失败”
    useMesh.setState({ toasts: [] });
    reportError({ code: "timeout", detail: "hub rpc timeout" });
    expect(useMesh.getState().toasts).toHaveLength(0);
    reportError(localHostError("写入失败", "保存文件失败"));
    expect(useMesh.getState().toasts[0]?.text).toBe("保存文件失败");
  });

  it("registerHostResume 处理系统时钟回拨（elapsed < 0）不挂死节流窗口", () => {
    let now = 10_000;
    vi.spyOn(Date, "now").mockImplementation(() => now);
    const handler = vi.fn();
    const off = registerHostResume(handler);
    try {
      window.dispatchEvent(new Event("mesh-host-resume"));
      expect(handler).toHaveBeenCalledTimes(1);
      // 模拟系统时钟回拨 1 小时
      now -= 3_600_000;
      window.dispatchEvent(new Event("mesh-host-resume"));
      expect(handler).toHaveBeenCalledTimes(2);
    } finally {
      off();
    }
  });

  it("updater.ts 在 getUpdateConfig 失败（configReady=false）时不按默认 autoCheck=true 偷偷触发自动检查", async () => {
    const checkUpdate = vi.fn(async () => ({ status: "up_to_date" as const, current: "0.7.0" }));
    const { bridge } = createTestBridge({
      capabilities: { canAutoUpdate: true },
      getUpdateState: async () => ({ status: "idle", current: "0.7.0" }),
      getUpdateConfig: async () => {
        throw new Error("config read failed");
      },
      checkUpdate,
    });
    await initUpdater(bridge);
    expect(checkUpdate).not.toHaveBeenCalled();
    expect(useUpdater.getState().state.status).toBe("idle");
  });

  it("lib/format.ts relCompact 与 nextRelCompactDelayMs 边界精确且不溢出 32 位定时上限", () => {
    const now = 10_000_000_000;
    expect(relCompact(now + 5_000, now)).toBe("<1m");
    expect(relCompact(now - 59_000, now)).toBe("<1m");
    expect(relCompact(now - 60_000, now)).toBe("1m");
    expect(relCompact(now - 59 * 60_000, now)).toBe("59m");
    expect(relCompact(now - 3_600_000, now)).toBe("1h");
    expect(relCompact(now - 23 * 3_600_000, now)).toBe("23h");
    expect(relCompact(now - 86_400_000, now)).toBe("1d");
    expect(relCompact(now - 29 * 86_400_000, now)).toBe("29d");
    expect(relCompact(now - 30 * 86_400_000, now)).toBe("1mo");
    expect(relCompact(now - 95 * 86_400_000, now)).toBe("3mo");

    expect(nextRelCompactDelayMs(now - 10_000, now)).toBe(50_050);
    expect(nextRelCompactDelayMs(now - 90_000, now)).toBe(30_050);
    expect(nextRelCompactDelayMs(now - 30 * 86_400_000, now)).toBeLessThanOrEqual(2_147_483_647);

    // R3-E P2-4: 非有限值返回 null；未来时间戳保留未钳制 rawAge 一次等到真实跳变点
    expect(nextRelCompactDelayMs(Number.NaN, now)).toBeNull();
    expect(nextRelCompactDelayMs(now, Number.POSITIVE_INFINITY)).toBeNull();
    expect(nextRelAgoDelayMs(Number.NaN, now)).toBeNull();
    expect(nextRelCompactDelayMs(now + 5_000, now)).toBe(65_050);
    expect(nextRelAgoDelayMs(now + 5_000, now)).toBe(50_050);
  });

  it("R3-E P1-5 & P1-6: Tauri 本地命令统一封装 localHostError 不被 SILENT 吞错，sliceUtf16Safe 不劈断 Emoji 代理对", async () => {
    tauriMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "mesh_update_check") throw { code: "transport", detail: "mirror unreachable" };
      if (cmd === "mesh_begin_save_file") throw { code: "storage", detail: "disk full" };
      if (cmd === "mesh_open_external") throw { code: "unsupported", detail: "no browser" };
      return undefined;
    });
    const tauriBridge = createTauriBridge();

    const checkErr = await tauriBridge.checkUpdate().catch((err: unknown) => err);
    reportError(checkErr);
    expect(useMesh.getState().toasts).toHaveLength(1);
    expect(useMesh.getState().toasts[0]?.text).toBe("检查更新失败");

    useMesh.setState({ toasts: [] });
    const saveErr = await tauriBridge.saveFile!({
      fileName: "a.txt",
      mimeType: "text/plain",
      chunks: (async function* () {
        yield "YQ==";
      })(),
    }).catch((err: unknown) => err);
    reportError(saveErr);
    expect(useMesh.getState().toasts[0]?.text).toBe("保存文件失败");
    expect(errorText(saveErr)).not.toContain("Hub");

    // sliceUtf16Safe 在高代理边界自动退 1 位，绝不留下孤立代理码元
    const emojis = "😀😀😀"; // length = 6 (3 surrogate pairs)
    expect(sliceUtf16Safe(emojis, 1)).toBe("");
    expect(sliceUtf16Safe(emojis, 3)).toBe("😀");
    expect(sliceUtf16Safe(emojis, 4)).toBe("😀😀");
    expect(sliceUtf16Safe(`a${emojis}`, 2)).toBe("a");
    expect(sliceUtf16Safe(`a${emojis}`, 3)).toBe("a😀");

    // offlineCacheCodec 截断长文本时同样保持代理对完整
    const boundaryText = `${"x".repeat(8191)}😀tail`;
    const tl = {
      ...foldEvents(
        [testEnvelope(1, "s1", { type: "user_message", text: boundaryText, images: [] })],
        EMPTY_TIMELINE,
      ),
      loaded: true,
    };
    const compacted = compactTimelineForCache(tl);
    const user = compacted?.entries[0];
    expect(user?.kind).toBe("user");
    if (user?.kind === "user") {
      // 末尾为 `…`，其前一个字符不得是孤立高代理（0xD800..0xDBFF）
      const beforeEllipsis = user.text.charCodeAt(user.text.length - 2);
      expect(beforeEllipsis < 0xd800 || beforeEllipsis > 0xdbff).toBe(true);
    }
  });
});
