// Android 原生 WebMessage 单通道桥接适配：仅由 `bridge/tauri.ts` 内部使用，界面层与状态层严禁直接感知。
// 底层经 `WebViewCompat.addWebMessageListener("MeshAndroidBridge", allowedOrigins)` 严格锁定主帧与可信 origin，
// 彻底隔绝 `<iframe sandbox="allow-scripts">` 预览页的跨源访问。

import { localHostError, type HubConnectionState, type SaveFileInput } from "./interface";

export interface AndroidWebMessageEvent {
  data: unknown;
}

export interface AndroidWebMessageBridge {
  postMessage(message: string): void;
  addEventListener?: (type: "message", listener: (event: AndroidWebMessageEvent) => void) => void;
  removeEventListener?: (
    type: "message",
    listener: (event: AndroidWebMessageEvent) => void,
  ) => void;
  onmessage?: ((event: AndroidWebMessageEvent) => void) | null;
}

interface AndroidBridgeWindow extends Window {
  MeshAndroidBridge?: AndroidWebMessageBridge;
  __meshCameraPermissionResult?: (granted: boolean) => void;
  __meshHandleBack?: () => boolean;
}

interface PendingBridgeRequest {
  resolve: (value: unknown) => void;
  reject: (reason: unknown) => void;
  timer: number;
}

const DEFAULT_BRIDGE_TIMEOUT_MS = 15_000;
const DEVICE_MODEL_TIMEOUT_MS = 1_500;
const HEAVY_BRIDGE_TIMEOUT_MS = 30_000;
const LATE_OK_TTL_MS = 60_000;
const MAX_LATE_OK_HANDLERS = 64;

interface LateOkEntry {
  handler: (value: unknown) => void;
  timer: number;
}

let nextRequestId = 0;
let attachedBridge: AndroidWebMessageBridge | null = null;
let cachedDeviceModel: string | null = null;
let cachedDeviceModelBridge: AndroidWebMessageBridge | null = null;
let pendingCameraRequest: Promise<boolean> | null = null;
const pendingRequests = new Map<number, PendingBridgeRequest>();
const lateOkHandlers = new Map<number, LateOkEntry>();
const backHandlers: Array<{ handler: () => boolean }> = [];

function clearLateOkHandlers(): void {
  for (const entry of lateOkHandlers.values()) {
    window.clearTimeout(entry.timer);
  }
  lateOkHandlers.clear();
}

function registerLateOkHandler(id: number, handler: (value: unknown) => void): void {
  while (lateOkHandlers.size >= MAX_LATE_OK_HANDLERS) {
    const oldestKey = lateOkHandlers.keys().next().value;
    if (oldestKey === undefined) break;
    const oldest = lateOkHandlers.get(oldestKey);
    if (oldest) window.clearTimeout(oldest.timer);
    lateOkHandlers.delete(oldestKey);
  }
  const timer = window.setTimeout(() => {
    lateOkHandlers.delete(id);
  }, LATE_OK_TTL_MS);
  lateOkHandlers.set(id, { handler, timer });
}

function dispatchAndroidBack(): boolean {
  const top = backHandlers[backHandlers.length - 1];
  return top ? top.handler() : false;
}

function win(): AndroidBridgeWindow {
  return window as AndroidBridgeWindow;
}

/** 当前宿主是否提供统一的 Android 原生 WebMessage 桥接通道；发现旧桥已消失时立即解绑清理在途请求。 */
export function hasAndroidBridge(): boolean {
  const ok = typeof win().MeshAndroidBridge?.postMessage === "function";
  if (!ok && attachedBridge) detachCurrentBridge();
  return ok;
}

function rejectAllPending(detail: string): void {
  for (const [id, entry] of pendingRequests) {
    window.clearTimeout(entry.timer);
    pendingRequests.delete(id);
    entry.reject(localHostError(detail, "本地设备桥接中断", "transport"));
  }
}

function handleBridgeMessage(event: AndroidWebMessageEvent): void {
  let parsed: unknown = event.data;
  if (typeof parsed === "string") {
    try {
      parsed = JSON.parse(parsed);
    } catch {
      return;
    }
  }
  if (!parsed || typeof parsed !== "object") return;
  const record = parsed as Record<string, unknown>;
  const id = record.id;
  if (typeof id !== "number" || !Number.isFinite(id) || id <= 0) return;
  const lateOk = lateOkHandlers.get(id);
  if (lateOk) {
    window.clearTimeout(lateOk.timer);
    lateOkHandlers.delete(id);
    if (record.ok === true) lateOk.handler(record.value);
    return;
  }
  const entry = pendingRequests.get(id);
  if (!entry) return;
  window.clearTimeout(entry.timer);
  pendingRequests.delete(id);
  if (record.ok === true) {
    entry.resolve(record.value);
    return;
  }
  const detail =
    typeof record.error === "string" && record.error.trim()
      ? record.error.trim()
      : "Android 原生桥接调用失败";
  entry.reject(localHostError(detail, "本地设备操作失败"));
}

function detachCurrentBridge(): void {
  if (!attachedBridge) return;
  try {
    if (typeof attachedBridge.removeEventListener === "function") {
      attachedBridge.removeEventListener("message", handleBridgeMessage);
    } else if (attachedBridge.onmessage === handleBridgeMessage) {
      attachedBridge.onmessage = null;
    }
  } catch {
    // 忽略旧桥接解绑异常，确保清理链路完整执行避免桥接永久卡死。
  }
  attachedBridge = null;
  cachedDeviceModel = null;
  cachedDeviceModelBridge = null;
  win().__meshCameraPermissionResult?.(false);
  pendingCameraRequest = null;
  clearLateOkHandlers();
  rejectAllPending("Android 原生桥接已断开");
}

function ensureAttachedBridge(): AndroidWebMessageBridge | null {
  const bridge = win().MeshAndroidBridge;
  if (!bridge || typeof bridge.postMessage !== "function") {
    detachCurrentBridge();
    return null;
  }
  if (attachedBridge !== bridge) {
    detachCurrentBridge();
    if (typeof bridge.addEventListener === "function") {
      bridge.addEventListener("message", handleBridgeMessage);
    } else {
      bridge.onmessage = handleBridgeMessage;
    }
    attachedBridge = bridge;
  }
  return bridge;
}

function postBridgeNotice(method: string, args: Record<string, unknown> = {}): boolean {
  const bridge = win().MeshAndroidBridge;
  if (!bridge || typeof bridge.postMessage !== "function") return false;
  try {
    bridge.postMessage(JSON.stringify({ id: 0, method, args }));
    return true;
  } catch {
    return false;
  }
}

function callBridge<T>(
  method: string,
  args: Record<string, unknown> = {},
  timeoutMs = DEFAULT_BRIDGE_TIMEOUT_MS,
  onLateOk?: (value: unknown) => void,
): Promise<T> {
  const bridge = ensureAttachedBridge();
  if (!bridge) {
    return Promise.reject(
      localHostError("当前宿主未提供 Android 原生桥接", "当前设备不支持此本地操作"),
    );
  }
  const id = ++nextRequestId;
  return new Promise<T>((resolve, reject) => {
    const timer = window.setTimeout(() => {
      if (!pendingRequests.delete(id)) return;
      if (onLateOk) registerLateOkHandler(id, onLateOk);
      reject(
        localHostError(`Android 原生桥接调用超时（${method}）`, "本地设备响应超时", "timeout"),
      );
    }, timeoutMs);
    pendingRequests.set(id, {
      resolve: (value) => resolve(value as T),
      reject,
      timer,
    });
    try {
      bridge.postMessage(JSON.stringify({ id, method, args }));
    } catch (err) {
      window.clearTimeout(timer);
      pendingRequests.delete(id);
      reject(
        localHostError(
          err instanceof Error ? err.message : "发送原生桥接消息失败",
          "本地设备桥接异常",
          "transport",
        ),
      );
    }
  });
}

/** 调起 Android 极简原生安装器校验包名/证书并拉起系统安装；需先授权未知来源时返回提示文案，出错时抛出本地宿主错误。 */
export async function installAndroidLocalApk(filePath: string): Promise<string | null> {
  if (!hasAndroidBridge()) {
    throw localHostError("当前宿主未提供 APK 安装能力", "无法安装更新包");
  }
  const raw = await callBridge<unknown>("installLocalApk", { filePath }, HEAVY_BRIDGE_TIMEOUT_MS);
  const res = typeof raw === "string" ? raw.trim() : "";
  if (!res) return null;
  if (res.startsWith("permission:")) {
    return res.slice("permission:".length).trim() || "请在系统设置中允许安装应用";
  }
  throw localHostError(res, "安装更新包失败");
}

interface AndroidKeepAliveTracker {
  onState(hubId: string, connection: HubConnectionState): void;
  removeHub(hubId: string): void;
  hasHub(hubId: string): boolean;
  syncSnapshot(entries: ReadonlyArray<readonly [string, HubConnectionState]>): void;
  reconcile(
    updates: ReadonlyArray<readonly [string, HubConnectionState]>,
    knownHubIds: ReadonlySet<string>,
    skipEvictIds: ReadonlySet<string>,
  ): void;
}

/** 根据连接状态事件与主动断连/移除同步 Android 前台保活服务；connecting/reconnecting 视为活跃态，防止重建期间误停服务。 */
export function createAndroidKeepAliveTracker(): AndroidKeepAliveTracker {
  const connectedHubs = new Map<string, string>();
  const pendingHubs = new Set<string>();
  let lastNotice: string | null = null;
  const sync = (forceStop = false) => {
    if (!hasAndroidBridge()) return;
    if (connectedHubs.size === 0 && pendingHubs.size === 0) {
      if (forceStop || lastNotice !== null) {
        postBridgeNotice("stopKeepAlive");
        lastNotice = null;
      }
      return;
    }
    if (connectedHubs.size === 0) {
      const text = "正在连接 Hub…";
      if (lastNotice === text) return;
      if (postBridgeNotice("startKeepAlive", { title: "MeshAgent", text })) {
        lastNotice = text;
      }
      return;
    }
    const names = [...connectedHubs.values()];
    const text =
      names.length === 1 ? `已连接 ${names[0]}` : `已连接 ${names[0]} 等 ${names.length} 台 Hub`;
    if (text === lastNotice) return;
    if (postBridgeNotice("startKeepAlive", { title: "MeshAgent", text })) {
      lastNotice = text;
    }
  };
  const applyState = (hubId: string, connection: HubConnectionState) => {
    if (connection.state === "connected") {
      connectedHubs.set(hubId, connection.server.name);
      pendingHubs.delete(hubId);
    } else if (connection.state === "connecting" || connection.state === "reconnecting") {
      connectedHubs.delete(hubId);
      pendingHubs.add(hubId);
    } else {
      connectedHubs.delete(hubId);
      pendingHubs.delete(hubId);
    }
  };
  return {
    onState(hubId: string, connection: HubConnectionState) {
      applyState(hubId, connection);
      sync(connection.state === "disconnected");
    },
    removeHub(hubId: string) {
      connectedHubs.delete(hubId);
      pendingHubs.delete(hubId);
      sync(true);
    },
    hasHub(hubId: string) {
      return connectedHubs.has(hubId) || pendingHubs.has(hubId);
    },
    syncSnapshot(entries: ReadonlyArray<readonly [string, HubConnectionState]>) {
      connectedHubs.clear();
      pendingHubs.clear();
      for (const [hubId, connection] of entries) applyState(hubId, connection);
      sync(true);
    },
    reconcile(
      updates: ReadonlyArray<readonly [string, HubConnectionState]>,
      knownHubIds: ReadonlySet<string>,
      skipEvictIds: ReadonlySet<string>,
    ) {
      for (const id of [...connectedHubs.keys()]) {
        if (!knownHubIds.has(id) && !skipEvictIds.has(id)) connectedHubs.delete(id);
      }
      for (const id of [...pendingHubs]) {
        if (!knownHubIds.has(id) && !skipEvictIds.has(id)) pendingHubs.delete(id);
      }
      for (const [hubId, connection] of updates) applyState(hubId, connection);
      sync(true);
    },
  };
}

/** 异步读取 Android 设备型号作为配对默认 Link 名称，带短超时并按桥接实例缓存非空结果；非 Android 宿主或查询失败返回 null。 */
export async function getAndroidDeviceModel(): Promise<string | null> {
  const bridge = ensureAttachedBridge();
  if (!bridge) return null;
  if (cachedDeviceModel && cachedDeviceModelBridge === bridge) return cachedDeviceModel;
  try {
    const raw = await callBridge<unknown>("deviceModel", {}, DEVICE_MODEL_TIMEOUT_MS);
    const trimmed = typeof raw === "string" ? raw.trim() : "";
    if (trimmed && attachedBridge === bridge) {
      cachedDeviceModel = trimmed;
      cachedDeviceModelBridge = bridge;
      return trimmed;
    }
    return trimmed || null;
  } catch {
    return null;
  }
}

/** 对接 Android 原生返回手势/按键回调，采用栈式注册避免重入或旧连接退订误删当前处理器。 */
export function registerAndroidBackHandler(handler: () => boolean): () => void {
  const target = win();
  const entry = { handler };
  backHandlers.push(entry);
  target.__meshHandleBack = dispatchAndroidBack;
  let removed = false;
  return () => {
    if (removed) return;
    removed = true;
    const idx = backHandlers.indexOf(entry);
    if (idx >= 0) backHandlers.splice(idx, 1);
    if (backHandlers.length === 0) {
      if (target.__meshHandleBack === dispatchAndroidBack) {
        delete target.__meshHandleBack;
      }
    } else {
      target.__meshHandleBack = dispatchAndroidBack;
    }
  };
}

/** 通过 Android 原生 Intent 打开外部 HTTP(S) 链接；非 Android 宿主返回 false。 */
export async function openAndroidExternal(url: string): Promise<boolean> {
  if (!hasAndroidBridge()) return false;
  try {
    return Boolean(await callBridge<unknown>("openExternal", { url }));
  } catch {
    return false;
  }
}

/** 查询当前应用是否已豁免 Android 电池优化；非 Android 宿主返回 true，查询失败按未豁免（false）处理。 */
export const androidNotificationsEnabled = () => callBridge<boolean>("notificationsEnabled");

export async function openAndroidNotificationSettings(): Promise<void> {
  await callBridge<boolean>("openNotificationSettings");
}

export async function isAndroidIgnoringBatteryOptimizations(): Promise<boolean> {
  if (!hasAndroidBridge()) return true;
  try {
    return Boolean(await callBridge<unknown>("isIgnoringBatteryOptimizations"));
  } catch {
    return false;
  }
}

/** 跳转 Android 系统电池优化设置页引导放行后台运行；返回系统是否成功打开设置页。 */
export async function requestAndroidIgnoreBatteryOptimizations(): Promise<boolean> {
  if (!hasAndroidBridge()) return false;
  return Boolean(await callBridge<boolean>("requestIgnoreBatteryOptimizations"));
}

/** 通过 Android 原生 ClipboardManager 写入文本（不受 WebView 手势超时或非 HTTPS 限制）；无原生桥或调用异常时返回 null 以便上层回退 Web 剪贴板。 */
export async function copyAndroidText(text: string): Promise<boolean | null> {
  if (!hasAndroidBridge()) return null;
  try {
    return Boolean(await callBridge<unknown>("copyText", { text }));
  } catch {
    return null;
  }
}

/** 分片将 Base64 文件流式写入 Android 系统「下载」（MediaStore.Downloads），规避 WebView 忽略 blob `<a download>` 的限制。 */
export async function saveAndroidFile(input: SaveFileInput): Promise<string> {
  if (!hasAndroidBridge()) {
    throw localHostError("当前宿主未提供原生文件保存能力", "保存文件失败");
  }
  const { signal } = input;
  signal?.throwIfAborted();
  const startedRaw = await callBridge<unknown>(
    "beginSaveFile",
    { fileName: input.fileName, mimeType: input.mimeType },
    HEAVY_BRIDGE_TIMEOUT_MS,
    (lateValue) => {
      const text = typeof lateValue === "string" ? lateValue : "";
      if (text.startsWith("ok:")) {
        const lateToken = text.slice(3).trim();
        if (lateToken) postBridgeNotice("abortSaveFile", { token: lateToken });
      }
    },
  );
  const started = typeof startedRaw === "string" ? startedRaw : "";
  if (!started.startsWith("ok:")) {
    const detail = started.startsWith("err:") ? started.slice(4) : started || "创建下载文件失败";
    throw localHostError(detail, "保存文件失败");
  }
  const token = started.slice(3).trim();
  if (!token) {
    throw localHostError("创建下载文件返回空令牌", "保存文件失败");
  }
  try {
    signal?.throwIfAborted();
    for await (const chunk of input.chunks) {
      signal?.throwIfAborted();
      const writeRaw = await callBridge<unknown>(
        "writeSaveFileChunk",
        { token, base64Chunk: chunk },
        HEAVY_BRIDGE_TIMEOUT_MS,
      );
      if (typeof writeRaw !== "string") {
        throw localHostError("写入文件分片返回异常", "保存文件失败");
      }
      const err = writeRaw.trim();
      if (err) {
        throw localHostError(err, "保存文件失败");
      }
      signal?.throwIfAborted();
    }
    signal?.throwIfAborted();
    const doneRaw = await callBridge<unknown>("finishSaveFile", { token }, HEAVY_BRIDGE_TIMEOUT_MS);
    const done = typeof doneRaw === "string" ? doneRaw : "";
    if (!done.startsWith("ok:")) {
      const detail = done.startsWith("err:") ? done.slice(4) : done || "保存文件失败";
      throw localHostError(detail, "保存文件失败");
    }
    // 原子落盘已完成不可撤回：不再检查取消信号或补发无效 abortSaveFile，如实返回保存文件名。
    return done.slice(3).trim() || input.fileName;
  } catch (err) {
    postBridgeNotice("abortSaveFile", { token });
    throw err;
  }
}

/** 同步 Android 顶部状态栏与底部导航栏亮暗外观（图标深浅与底色跟随 App 主题）。 */
export function setAndroidSystemTheme(dark: boolean): void {
  postBridgeNotice("setSystemTheme", { dark });
}

/** 通过 Android 原生桥申请相机动态权限，并发调用复用在途 Promise；非 Android 宿主直接返回 true。 */
export function requestAndroidCamera(): Promise<boolean> {
  if (!ensureAttachedBridge()) return Promise.resolve(true);
  if (pendingCameraRequest) return pendingCameraRequest;
  let settled = false;
  let req: Promise<boolean> | null = null;
  req = new Promise<boolean>((resolve) => {
    const finish = (granted: boolean) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      if (req && pendingCameraRequest === req) pendingCameraRequest = null;
      if (win().__meshCameraPermissionResult === finish) {
        delete win().__meshCameraPermissionResult;
      }
      resolve(granted);
    };
    const timer = window.setTimeout(() => finish(false), HEAVY_BRIDGE_TIMEOUT_MS);
    win().__meshCameraPermissionResult = finish;
    if (!postBridgeNotice("requestCameraPermission")) {
      finish(false);
    }
  });
  if (!settled) pendingCameraRequest = req;
  return req;
}
