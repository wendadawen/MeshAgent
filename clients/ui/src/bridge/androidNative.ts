// Android 原生 WebView 桥接适配：仅由 `bridge/tauri.ts` 内部使用，界面层与状态层严禁直接感知。

import type { BridgeEvent, SetUpdateConfigInput, UpdateConfig, UpdateState } from "./interface";

interface AndroidNativeUpdater {
  getStateJson(): string;
  getConfigJson(): string;
  setConfig(mode: string, customUrl: string, autoCheck: boolean): string;
  check(): void;
  install(): void;
}

interface AndroidNativeHost {
  requestCameraPermission(): void;
  startKeepAlive?(title: string, text: string): void;
  stopKeepAlive?(): void;
  openExternal?(url: string): boolean;
  deviceModel?(): string;
  isIgnoringBatteryOptimizations?(): boolean;
  requestIgnoreBatteryOptimizations?(): boolean;
}

interface AndroidBridgeWindow extends Window {
  MeshAndroidUpdater?: AndroidNativeUpdater;
  MeshAndroidHost?: AndroidNativeHost;
  __meshAndroidUpdateState?: (rawJson: string) => void;
  __meshCameraPermissionResult?: (granted: boolean) => void;
  __meshHandleBack?: () => boolean;
}

const DEFAULT_CONFIG: UpdateConfig = {
  mode: "auto",
  customUrl: "",
  autoCheck: true,
  builtinMirrors: ["https://ghfast.top/", "https://gh-proxy.org/"],
};

function win(): AndroidBridgeWindow {
  return window as AndroidBridgeWindow;
}

export function getAndroidUpdater(): AndroidNativeUpdater | null {
  return win().MeshAndroidUpdater ?? null;
}

export function parseAndroidUpdateState(raw: string): UpdateState {
  try {
    const parsed = JSON.parse(raw) as UpdateState;
    if (parsed && typeof parsed.status === "string") return parsed;
  } catch {
    // 忽略损坏 JSON
  }
  return { status: "idle", current: "" };
}

export function parseAndroidUpdateConfig(raw: string): UpdateConfig {
  const parsed = JSON.parse(raw) as Partial<UpdateConfig> & { error?: string };
  if (typeof parsed.error === "string" && parsed.error.trim()) {
    throw { code: "invalid_input", detail: parsed.error };
  }
  return {
    mode: parsed.mode === "direct" || parsed.mode === "custom" ? parsed.mode : "auto",
    customUrl: typeof parsed.customUrl === "string" ? parsed.customUrl : "",
    autoCheck: typeof parsed.autoCheck === "boolean" ? parsed.autoCheck : true,
    builtinMirrors: Array.isArray(parsed.builtinMirrors)
      ? parsed.builtinMirrors.filter((v): v is string => typeof v === "string")
      : DEFAULT_CONFIG.builtinMirrors,
  };
}

const updateListeners = new Set<(state: UpdateState) => void>();

export function subscribeAndroidUpdater(listener: (state: UpdateState) => void): () => void {
  updateListeners.add(listener);
  win().__meshAndroidUpdateState = (rawJson: string) => {
    const state = parseAndroidUpdateState(rawJson);
    updateListeners.forEach((fn) => fn(state));
  };
  return () => {
    updateListeners.delete(listener);
  };
}

/** 触发 Android 检查更新，并等待本次检查结束后的状态（超时返回当前快照）。 */
export function checkAndroidUpdate(updater: AndroidNativeUpdater): Promise<UpdateState> {
  return new Promise((resolve) => {
    let done = false;
    const finish = (state: UpdateState) => {
      if (done) return;
      done = true;
      window.clearTimeout(timer);
      off();
      resolve(state);
    };
    const off = subscribeAndroidUpdater((state) => {
      if (state.status !== "checking") finish(state);
    });
    const timer = window.setTimeout(() => {
      finish(parseAndroidUpdateState(updater.getStateJson()));
    }, 30_000);
    updater.check();
  });
}

export function setAndroidUpdateConfig(
  updater: AndroidNativeUpdater,
  input: SetUpdateConfigInput,
): UpdateConfig {
  return parseAndroidUpdateConfig(updater.setConfig(input.mode, input.customUrl, input.autoCheck));
}

/** 根据连接状态事件同步 Android 前台保活服务；仅当在线集合或展示文案真正变化时调用，避免每 20s 心跳重复拉起前台服务。 */
export function createAndroidKeepAliveTracker(): (event: BridgeEvent) => void {
  const connectedHubs = new Map<string, string>();
  let lastNotice: string | null = null;
  return (event: BridgeEvent) => {
    if (event.kind !== "state_changed") return;
    if (event.connection.state === "connected") {
      connectedHubs.set(event.hubId, event.connection.server.name);
    } else if (event.connection.state === "disconnected") {
      connectedHubs.delete(event.hubId);
    } else {
      return;
    }
    const host = win().MeshAndroidHost;
    if (!host?.startKeepAlive || !host.stopKeepAlive) return;
    if (connectedHubs.size === 0) {
      if (lastNotice !== null) {
        lastNotice = null;
        host.stopKeepAlive();
      }
      return;
    }
    const names = [...connectedHubs.values()];
    const text =
      names.length === 1 ? `已连接 ${names[0]}` : `已连接 ${names[0]} 等 ${names.length} 台 Hub`;
    if (text === lastNotice) return;
    lastNotice = text;
    host.startKeepAlive("MeshAgent", text);
  };
}

/** 读取 Android 设备型号作为配对默认 Link 名称，非 Android 宿主返回 null。 */
export function getAndroidDeviceModel(): string | null {
  const raw = win().MeshAndroidHost?.deviceModel?.()?.trim();
  return raw ? raw : null;
}

/** 对接 Android 原生返回手势/按键回调，将全局窗口桥接严格收口在 bridge 层内。 */
export function registerAndroidBackHandler(handler: () => boolean): () => void {
  const target = win();
  target.__meshHandleBack = handler;
  return () => {
    if (target.__meshHandleBack === handler) delete target.__meshHandleBack;
  };
}

/** 统一监听前台恢复（标准页面可见性切换 + Android Activity onResume），短窗口去重避免双触发。 */
export function registerHostResume(handler: () => void): () => void {
  let lastFired = 0;
  const onVisible = () => {
    if (document.visibilityState === "hidden") return;
    const now = Date.now();
    if (now - lastFired < 300) return;
    lastFired = now;
    handler();
  };
  document.addEventListener("visibilitychange", onVisible);
  window.addEventListener("mesh-host-resume", onVisible);
  return () => {
    document.removeEventListener("visibilitychange", onVisible);
    window.removeEventListener("mesh-host-resume", onVisible);
  };
}

/** 通过 Android 原生 Intent 打开外部 HTTP(S) 链接；非 Android 宿主返回 false。 */
export function openAndroidExternal(url: string): boolean {
  const host = win().MeshAndroidHost;
  return host?.openExternal ? host.openExternal(url) : false;
}

/** 查询 Android 宿主是否支持电池优化检测与引导。 */
export function hasAndroidBatteryOptControl(): boolean {
  const host = win().MeshAndroidHost;
  return Boolean(host?.isIgnoringBatteryOptimizations && host?.requestIgnoreBatteryOptimizations);
}

/** 查询当前应用是否已豁免 Android 电池优化；非 Android 宿主默认返回 true。 */
export function isAndroidIgnoringBatteryOptimizations(): boolean {
  const host = win().MeshAndroidHost;
  return host?.isIgnoringBatteryOptimizations
    ? Boolean(host.isIgnoringBatteryOptimizations())
    : true;
}

/** 跳转 Android 系统电池优化设置页引导放行后台运行。 */
export function requestAndroidIgnoreBatteryOptimizations(): void {
  win().MeshAndroidHost?.requestIgnoreBatteryOptimizations?.();
}

/** 通过 Android 原生桥申请相机动态权限，非 Android 宿主直接返回 true；超时按拒绝处理并清理回调。 */
export function requestAndroidCamera(): Promise<boolean> {
  const host = win().MeshAndroidHost;
  if (!host) return Promise.resolve(true);
  return new Promise((resolve) => {
    let settled = false;
    const finish = (granted: boolean) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      if (win().__meshCameraPermissionResult === finish) {
        delete win().__meshCameraPermissionResult;
      }
      resolve(granted);
    };
    win().__meshCameraPermissionResult = finish;
    const timer = window.setTimeout(() => finish(false), 15_000);
    host.requestCameraPermission();
  });
}
