import { afterEach, describe, expect, it, vi } from "vitest";
import { announceAlerts, bindActiveSessionSync, bindNotifyToastCleanup } from "../src/state/notify";
import {
  activeNotifyToastKeys,
  clearAllNotifyToasts,
  setNotifyToastNavigator,
  showNotifyToast,
} from "../src/state/notifyToast";
import { useMesh } from "../src/state/store";
import { createTestBridge } from "./fixtures/bridge";
import { stubMatchMedia } from "./fixtures/stubs";

const origHidden = Object.getOwnPropertyDescriptor(document, "hidden");
const origHasFocus = Object.getOwnPropertyDescriptor(document, "hasFocus");

function setDocumentHidden(hidden: boolean) {
  Object.defineProperty(document, "hidden", { configurable: true, value: hidden });
  document.dispatchEvent(new Event("visibilitychange"));
}

describe("bindActiveSessionSync", () => {
  afterEach(() => {
    if (origHidden) {
      Object.defineProperty(document, "hidden", origHidden);
    } else {
      Reflect.deleteProperty(document, "hidden");
    }
    if (origHasFocus) {
      Object.defineProperty(document, "hasFocus", origHasFocus);
    } else {
      Reflect.deleteProperty(document, "hasFocus");
    }
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    setNotifyToastNavigator(null);
    clearAllNotifyToasts();
    useMesh.setState({
      toasts: [],
      hubId: null,
      activeId: null,
      mode: "chat",
      narrowView: "list",
    });
  });

  it("桌面端或不支持原生后台通知时不触发同步", () => {
    const syncActiveSession = vi.fn().mockResolvedValue(undefined);
    const { bridge } = createTestBridge({
      capabilities: {
        platform: "macos",
        canNativeNotify: true,
        nativeBackgroundNotify: false,
      },
      syncActiveSession,
    });
    useMesh.setState({ hubId: "hub-1", activeId: "s-1", mode: "chat", narrowView: "chat" });
    const off = bindActiveSessionSync(bridge);
    off();
    expect(syncActiveSession).not.toHaveBeenCalled();
  });

  it("移动端在切会话、切非聊天页、切后台与卸载时准确同步前台会话", () => {
    stubMatchMedia(true);
    setDocumentHidden(false);
    const calls: Array<{ hubId: string; sessionId: string } | null> = [];
    const syncActiveSession = vi.fn((target: { hubId: string; sessionId: string } | null) => {
      calls.push(target);
      return Promise.resolve();
    });
    const { bridge } = createTestBridge({
      capabilities: {
        platform: "android",
        canNativeNotify: true,
        nativeBackgroundNotify: true,
        canManageBatteryOptimization: true,
        canScanQr: true,
        hasHardwareKeyboard: false,
      },
      syncActiveSession,
    });

    useMesh.setState({ hubId: "hub-1", activeId: "s-1", mode: "chat", narrowView: "list" });
    const off = bindActiveSessionSync(bridge);
    expect(calls).toEqual([null]);

    // 窄屏进入聊天页 -> 同步当前会话。
    useMesh.setState({ narrowView: "chat" });
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-1" });

    // 重复无关字段变化不触发重复 IPC。
    const countBefore = calls.length;
    useMesh.setState({ hubId: "hub-1", activeId: "s-1", mode: "chat", narrowView: "chat" });
    expect(calls.length).toBe(countBefore);

    // 切换到另一会话。
    useMesh.setState({ activeId: "s-2" });
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-2" });

    // 切到后台 -> 清为 null，回到前台 -> 恢复。
    setDocumentHidden(true);
    expect(calls.at(-1)).toBeNull();
    setDocumentHidden(false);
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-2" });

    // 离开聊天模式（设置页等）-> 清为 null。
    useMesh.setState({ mode: "settings" });
    expect(calls.at(-1)).toBeNull();

    // 恢复聊天模式后触发 pagehide -> 清为 null，pageshow -> 恢复。
    useMesh.setState({ mode: "chat" });
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-2" });
    window.dispatchEvent(new Event("pagehide"));
    expect(calls.at(-1)).toBeNull();
    window.dispatchEvent(new Event("pageshow"));
    expect(calls.at(-1)).toEqual({ hubId: "hub-1", sessionId: "s-2" });

    // 卸载时清为 null。
    off();
    expect(calls.at(-1)).toBeNull();
  });

  it("移动端 nativeBackgroundNotify 为真时不叠加应用内 Toast，bindNotifyToastCleanup 响应窄屏媒体查询变化", () => {
    let narrowMatches = true;
    const mediaListeners = new Set<() => void>();
    vi.stubGlobal(
      "matchMedia",
      vi.fn().mockImplementation((query: string) => ({
        get matches() {
          return narrowMatches;
        },
        media: query,
        onchange: null,
        addListener: vi.fn(),
        removeListener: vi.fn(),
        addEventListener: vi.fn((_ev: string, fn: () => void) => mediaListeners.add(fn)),
        removeEventListener: vi.fn((_ev: string, fn: () => void) => mediaListeners.delete(fn)),
        dispatchEvent: vi.fn(),
      })),
    );
    setDocumentHidden(false);
    Object.defineProperty(document, "hasFocus", { configurable: true, value: () => true });
    clearAllNotifyToasts();
    useMesh.setState({
      toasts: [],
      hubId: "hub-1",
      activeId: "s-1",
      mode: "chat",
      narrowView: "list",
    });
    setNotifyToastNavigator(() => undefined);

    const { bridge } = createTestBridge({
      capabilities: {
        platform: "android",
        canNativeNotify: true,
        nativeBackgroundNotify: true,
      },
    });
    const notifySpy = vi.spyOn(bridge, "notify");
    announceAlerts(bridge, [
      {
        title: "后台会话",
        kind: "approval",
        error: null,
        away: true,
        target: { hubId: "hub-1", sessionId: "s-2", kind: "approval", requestId: "ap-1" },
      },
    ]);
    expect(notifySpy).not.toHaveBeenCalled();
    expect(useMesh.getState().toasts).toHaveLength(0);

    // 窄屏列表切宽屏（自动看到活跃会话 s-1）时，bindNotifyToastCleanup 立即撤回 s-1 的过期 Toast
    showNotifyToast(
      {
        title: "当前会话",
        kind: "approval",
        error: null,
        away: true,
        target: { hubId: "hub-1", sessionId: "s-1", kind: "approval", requestId: "ap-narrow" },
      },
      "等待审批",
    );
    const dismissNativeSpy = vi.fn(async () => undefined);
    expect(activeNotifyToastKeys()).toHaveLength(1);
    const offCleanup = bindNotifyToastCleanup({
      ...bridge,
      dismissSessionNotifications: dismissNativeSpy,
    });
    expect(activeNotifyToastKeys()).toHaveLength(1);
    expect(dismissNativeSpy).not.toHaveBeenCalled();
    narrowMatches = false;
    for (const fn of mediaListeners) fn();
    expect(activeNotifyToastKeys()).toHaveLength(0);
    expect(dismissNativeSpy).toHaveBeenCalledWith("hub-1", "s-1");
    offCleanup();
    setNotifyToastNavigator(null);
    clearAllNotifyToasts();
  });
});
