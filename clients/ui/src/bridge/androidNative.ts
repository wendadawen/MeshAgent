// Android 原生 WebView 桥接适配：仅由 `bridge/tauri.ts` 内部使用，界面层与状态层严禁直接感知。

import type { BridgeEvent } from "./interface";

interface AndroidNativeInstaller {
  installLocalApk(filePath: string): string;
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
  MeshAndroidUpdater?: AndroidNativeInstaller;
  MeshAndroidHost?: AndroidNativeHost;
  __meshCameraPermissionResult?: (granted: boolean) => void;
  __meshHandleBack?: () => boolean;
}

function win(): AndroidBridgeWindow {
  return window as AndroidBridgeWindow;
}

/** 当前宿主是否提供 Android 本地 APK 安装器（供 Rust 更新引擎下载验签后拉起系统安装）。 */
export function hasAndroidApkInstaller(): boolean {
  return typeof win().MeshAndroidUpdater?.installLocalApk === "function";
}

/** 调起 Android 极简原生安装器校验包名/证书并拉起系统安装；出错时抛出标准 ErrorPayload。 */
export function installAndroidLocalApk(filePath: string): void {
  const installer = win().MeshAndroidUpdater;
  if (!installer?.installLocalApk) {
    throw { code: "unsupported", detail: "当前宿主未提供 APK 安装能力" };
  }
  const err = installer.installLocalApk(filePath)?.trim();
  if (err) {
    throw { code: "storage", detail: err };
  }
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
    const timer = window.setTimeout(() => finish(false), 30_000);
    win().__meshCameraPermissionResult = finish;
    host.requestCameraPermission();
  });
}
