// Android 原生 WebView 桥接适配：仅由 `bridge/tauri.ts` 内部使用，界面层与状态层严禁直接感知。

import type { BridgeEvent, HubConnectionState, SaveFileInput } from "./interface";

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
  copyText?(text: string): boolean;
  beginSaveFile?(fileName: string, mimeType: string): string;
  writeSaveFileChunk?(token: string, base64Chunk: string): string;
  finishSaveFile?(token: string): string;
  abortSaveFile?(token: string): void;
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

/** 调起 Android 极简原生安装器校验包名/证书并拉起系统安装；需先授权未知来源时返回提示文案，出错时抛出标准 ErrorPayload。 */
export function installAndroidLocalApk(filePath: string): string | null {
  const installer = win().MeshAndroidUpdater;
  if (!installer?.installLocalApk) {
    throw { code: "unsupported", detail: "当前宿主未提供 APK 安装能力" };
  }
  const res = installer.installLocalApk(filePath)?.trim();
  if (!res) return null;
  if (res.startsWith("permission:")) {
    return res.slice("permission:".length).trim() || "请在系统设置中允许安装应用";
  }
  throw { code: "storage", detail: res };
}

export interface AndroidKeepAliveTracker {
  onEvent(event: BridgeEvent): void;
  onState(hubId: string, connection: HubConnectionState): void;
  removeHub(hubId: string): void;
  hasHub(hubId: string): boolean;
  syncSnapshot(entries: ReadonlyArray<readonly [string, HubConnectionState]>): void;
}

/** 当前宿主是否提供 Android 前台保活控制能力。 */
export function hasAndroidKeepAlive(): boolean {
  const host = win().MeshAndroidHost;
  return Boolean(host?.startKeepAlive && host?.stopKeepAlive);
}

/** 根据连接状态事件与主动断连/移除同步 Android 前台保活服务；取消对空表和 lastNotice 的停服短路抑制，避免 Activity 重建后留下僵尸前台服务。 */
export function createAndroidKeepAliveTracker(): AndroidKeepAliveTracker {
  const connectedHubs = new Map<string, string>();
  let lastNotice: string | null = null;
  const sync = (forceStop = false) => {
    const host = win().MeshAndroidHost;
    if (!host?.startKeepAlive || !host.stopKeepAlive) return;
    if (connectedHubs.size === 0) {
      if (forceStop || lastNotice !== null) {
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
  const onState = (hubId: string, connection: HubConnectionState) => {
    if (connection.state === "connected") {
      connectedHubs.set(hubId, connection.server.name);
      sync();
    } else if (connection.state === "disconnected") {
      connectedHubs.delete(hubId);
      sync(true);
    }
  };
  return {
    onEvent(event: BridgeEvent) {
      if (event.kind !== "state_changed") return;
      onState(event.hubId, event.connection);
    },
    onState,
    removeHub(hubId: string) {
      connectedHubs.delete(hubId);
      sync(true);
    },
    hasHub(hubId: string) {
      return connectedHubs.has(hubId);
    },
    syncSnapshot(entries: ReadonlyArray<readonly [string, HubConnectionState]>) {
      connectedHubs.clear();
      for (const [hubId, connection] of entries) {
        if (connection.state === "connected") {
          connectedHubs.set(hubId, connection.server.name);
        }
      }
      sync(true);
    },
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

/** 统一监听前台恢复与原生切网唤醒（visibilitychange 仅前台触发，mesh-host-resume 前后台均生效），前缘立发+300ms 尾缘补调避免吞掉紧随其后的真实切网。 */
export function registerHostResume(handler: () => void): () => void {
  const THROTTLE_MS = 300;
  let lastFired = 0;
  let trailingTimer = 0;
  const invoke = () => {
    lastFired = Date.now();
    handler();
  };
  const fire = () => {
    const elapsed = Date.now() - lastFired;
    if (elapsed >= THROTTLE_MS) {
      if (trailingTimer) {
        window.clearTimeout(trailingTimer);
        trailingTimer = 0;
      }
      invoke();
      return;
    }
    if (!trailingTimer) {
      trailingTimer = window.setTimeout(() => {
        trailingTimer = 0;
        invoke();
      }, THROTTLE_MS - elapsed);
    }
  };
  const onVisible = () => {
    if (document.visibilityState === "hidden") return;
    fire();
  };
  document.addEventListener("visibilitychange", onVisible);
  window.addEventListener("mesh-host-resume", fire);
  return () => {
    if (trailingTimer) {
      window.clearTimeout(trailingTimer);
      trailingTimer = 0;
    }
    document.removeEventListener("visibilitychange", onVisible);
    window.removeEventListener("mesh-host-resume", fire);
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

/** 当前宿主是否提供 Android 原生剪贴板写入桥接。 */
export function hasAndroidClipboard(): boolean {
  return typeof win().MeshAndroidHost?.copyText === "function";
}

/** 通过 Android 原生 ClipboardManager 写入文本（不受 WebView 手势超时或非 HTTPS 限制）。 */
export function copyAndroidText(text: string): boolean {
  const host = win().MeshAndroidHost;
  return host?.copyText ? Boolean(host.copyText(text)) : false;
}

/** 当前宿主是否提供 Android 原生下载目录写入桥接。 */
export function hasAndroidFileSaver(): boolean {
  const host = win().MeshAndroidHost;
  return Boolean(
    host?.beginSaveFile && host?.writeSaveFileChunk && host?.finishSaveFile && host?.abortSaveFile,
  );
}

/** 分片将 Base64 文件流式写入 Android 系统「下载」（MediaStore.Downloads），规避 WebView 忽略 blob `<a download>` 的限制。 */
export async function saveAndroidFile(input: SaveFileInput): Promise<string> {
  const host = win().MeshAndroidHost;
  if (
    !host?.beginSaveFile ||
    !host?.writeSaveFileChunk ||
    !host?.finishSaveFile ||
    !host?.abortSaveFile
  ) {
    throw { code: "unsupported", detail: "当前宿主未提供原生文件保存能力" };
  }
  const started = host.beginSaveFile(input.fileName, input.mimeType) ?? "";
  if (!started.startsWith("ok:")) {
    const detail = started.startsWith("err:") ? started.slice(4) : started || "创建下载文件失败";
    throw { code: "storage", detail };
  }
  const token = started.slice(3);
  try {
    for await (const chunk of input.chunks) {
      const err = host.writeSaveFileChunk(token, chunk)?.trim();
      if (err) {
        throw { code: "storage", detail: err };
      }
    }
    const done = host.finishSaveFile(token) ?? "";
    if (!done.startsWith("ok:")) {
      const detail = done.startsWith("err:") ? done.slice(4) : done || "保存文件失败";
      throw { code: "storage", detail };
    }
    return done.slice(3) || input.fileName;
  } catch (err) {
    try {
      host.abortSaveFile(token);
    } catch {
      // 忽略清理异常，保留原始保存错误
    }
    throw err;
  }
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
