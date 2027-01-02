// 通信桥单例、Hub 代际号守卫、底层 RPC 与无状态宿主能力代理：解开 connection / ui / hubSync 之间的循环依赖。

import {
  registerHostResume,
  type ClientBridge,
  type HubEntry,
  type HubNetworkDiagnostics,
  type HubNetworkPatch,
  type SaveFileInput,
} from "../bridge/interface";
import type { Command, Reply } from "../protocol";
import { fail, reportActionError, reportError, toError, unexpected } from "./errors";
import { parseSafeHttpUrl } from "../lib/format";
import { isOnThisMachine } from "./localHub";
import {
  awaitQuietReconnectAfterDisconnect,
  isQuietReconnecting,
  waitForReconnectIfQuiet,
} from "./reconnectGrace";
import { useMesh } from "./store";

const DEFAULT_CAPABILITIES = {
  platform: "web" as const,
  canStartLocalHub: false,
  canNativeNotify: false,
  nativeBackgroundNotify: false,
  canManageBatteryOptimization: false,
  canAutoUpdate: false,
  canScanQr: false,
  hasHardwareKeyboard: true,
  canNativeBrowser: false,
};

let bridge: ClientBridge | null = null;
let generation = 0;
let hubEpoch = 0;
let hubGenSeq = 0;
let hubGenBase = 0;
const hubGen = new Map<string, number>();
const hubNetworkSeq = new Map<string, number>();
const hubNetworkCommittedSeq = new Map<string, number>();
const epochListeners = new Set<() => void>();
let windowFullScreen = false;
let fullScreenSeq = 0;
let offBridgeFullScreen: (() => void) | null = null;
const fullScreenListeners = new Set<(fullscreen: boolean) => void>();

function emitWindowFullScreen(next: boolean) {
  if (windowFullScreen === next) return;
  windowFullScreen = next;
  for (const listener of [...fullScreenListeners]) listener(next);
}

export const getBridge = () => bridge;
export const setBridge = (next: ClientBridge | null) => {
  offBridgeFullScreen?.();
  offBridgeFullScreen = null;
  bridge = next;
  const seq = (fullScreenSeq += 1);
  if (!next) {
    emitWindowFullScreen(false);
    return;
  }
  offBridgeFullScreen =
    next.onFullScreenChange?.((value) => {
      if (seq === fullScreenSeq) emitWindowFullScreen(Boolean(value));
    }) ?? null;
  if (next.isFullScreen) {
    void next
      .isFullScreen()
      .then((value) => {
        if (seq === fullScreenSeq) emitWindowFullScreen(Boolean(value));
      })
      .catch(() => undefined);
  } else {
    emitWindowFullScreen(false);
  }
};

export function resetWindowFullScreen() {
  offBridgeFullScreen?.();
  offBridgeFullScreen = null;
  fullScreenSeq += 1;
  emitWindowFullScreen(false);
}

export const getWindowFullScreen = (): boolean => windowFullScreen;

export const isWindowFullScreen = (): Promise<boolean> => {
  if (!bridge?.isFullScreen) return Promise.resolve(windowFullScreen);
  const seq = fullScreenSeq;
  return bridge
    .isFullScreen()
    .then((value) => {
      const next = Boolean(value);
      if (seq === fullScreenSeq) emitWindowFullScreen(next);
      return next;
    })
    .catch(() => windowFullScreen);
};

export function subscribeWindowFullScreen(listener: (fullscreen: boolean) => void): () => void {
  fullScreenListeners.add(listener);
  return () => {
    fullScreenListeners.delete(listener);
  };
}
export function requireBridge(): ClientBridge {
  if (!bridge) throw new Error("通信桥未就绪");
  return bridge;
}

export const currentGeneration = () => generation;
export const nextGeneration = () => (generation += 1);
export const isGeneration = (gen: number) => gen === generation;

export const currentHubEpoch = () => hubEpoch;
export const isHubEpoch = (epoch: number) => epoch === hubEpoch;
export const bumpHubEpoch = () => {
  hubEpoch += 1;
  for (const listener of [...epochListeners]) listener();
  return hubEpoch;
};
export function subscribeHubEpoch(listener: () => void): () => void {
  epochListeners.add(listener);
  return () => {
    epochListeners.delete(listener);
  };
}

export const currentHubGen = (hubId: string | null) =>
  hubId ? (hubGen.get(hubId) ?? hubGenBase) : hubGenBase;
export const isHubGen = (hubId: string | null, gen: number) => currentHubGen(hubId) === gen;
export const bumpHubGen = (hubId: string) => hubGen.set(hubId, (hubGenSeq += 1));
export const resetHubGens = () => {
  hubGenBase = hubGenSeq += 1;
  hubGen.clear();
};

const remoteCapsCache = new WeakMap<ClientBridge["capabilities"], ClientBridge["capabilities"]>();

export function capabilities() {
  const caps = bridge?.capabilities ?? DEFAULT_CAPABILITIES;
  if (!caps.canNativeBrowser) return caps;
  const { hubId, hubs } = useMesh.getState();
  if (hubId) {
    const current = hubs.find((item) => item.hubId === hubId);
    if (current && isOnThisMachine(current)) return caps;
  }
  let remoteCaps = remoteCapsCache.get(caps);
  if (!remoteCaps) {
    remoteCaps = { ...caps, canNativeBrowser: false };
    remoteCapsCache.set(caps, remoteCaps);
  }
  return remoteCaps;
}

/** 发送指令到当前 Hub。 */
export function invoke(command: Command): Promise<Reply> {
  const hubId = useMesh.getState().hubId;
  if (!hubId || !bridge) return Promise.reject(fail("disconnected"));
  return bridge.invoke(hubId, command);
}

/** 一次用户操作的幂等键：断线补发时沿用，Hub 只执行一次。 */
export const newIdempotencyKey = (): string =>
  typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;

/** 按键防重入锁：同一键在飞期间直接返回回落值，结束时自动释放。 */
export async function withLock<T>(
  set: Set<string>,
  key: string,
  fallback: T,
  task: () => Promise<T>,
): Promise<T> {
  if (set.has(key)) return fallback;
  set.add(key);
  try {
    return await task();
  } finally {
    set.delete(key);
  }
}

/** 重复执行结果不变的指令，不带键也能补发。 */
const REPEATABLE: ReadonlySet<Command["type"]> = new Set<Command["type"]>([
  "get_session",
  "mark_session_read",
  "update_queued_message",
]);
const canResend = (command: Command) =>
  REPEATABLE.has(command.type) ||
  ("idempotency_key" in command && command.idempotency_key !== undefined);

/** 闪断期间先等恢复再发；请求撞上断线且重复执行无害时，恢复后补发一次。 */
export async function invokeWithQuietWait(command: Command): Promise<Reply> {
  const epoch = currentHubEpoch();
  const isCurrent = () => isHubEpoch(epoch);
  if (isQuietReconnecting(useMesh.getState())) {
    const recovered = await waitForReconnectIfQuiet(isCurrent);
    if (!recovered || !isCurrent()) throw fail("disconnected");
  }
  const startConn = useMesh.getState().connection;
  const startConnGen = startConn.state === "connected" ? startConn.connGen : undefined;
  try {
    return await invoke(command);
  } catch (err) {
    if (!canResend(command)) throw err;
    const nowConn = useMesh.getState().connection;
    const alreadyRecovered =
      startConnGen !== undefined &&
      nowConn.state === "connected" &&
      nowConn.connGen !== undefined &&
      nowConn.connGen !== startConnGen;
    const { code } = toError(err);
    // 请求挂在已经换掉的旧链路上，超时也等同断线。
    const lost = code === "disconnected" || (code === "timeout" && alreadyRecovered);
    if (
      lost &&
      isCurrent() &&
      (alreadyRecovered || ((await awaitQuietReconnectAfterDisconnect(isCurrent)) && isCurrent()))
    ) {
      return await invoke(command);
    }
    throw err;
  }
}

/** 按判别联合校验预期响应类型，失配或空值时统一抛协议异常（配合外层 invoke 调用可保持测试 spy 透传）。 */
export function expectReply<T extends Reply["type"]>(
  reply: Reply,
  expected: T,
): Extract<Reply, { type: T }> {
  if (!reply || typeof reply !== "object" || typeof reply.type !== "string") {
    throw fail("unknown", `意外的返回：${reply === null ? "null" : typeof reply}`);
  }
  if (reply.type !== expected) throw unexpected(reply);
  return reply as Extract<Reply, { type: T }>;
}

/** 执行用户操作：失败时返回回落值；仍是同一台 Hub 就提示，在线时超时也提示。后台读取自带 `onError` 静音。 */
export async function runEpoch<T>(
  task: (epoch: number) => Promise<T>,
  fallback: T,
  onError?: (err: unknown, epoch: number) => void,
): Promise<T> {
  const epoch = currentHubEpoch();
  try {
    return await task(epoch);
  } catch (err) {
    if (onError) onError(err, epoch);
    else if (isHubEpoch(epoch)) reportActionError(err);
    return fallback;
  }
}

export async function updateHubNetwork(hubId: string, patch: HubNetworkPatch): Promise<HubEntry> {
  const b = requireBridge();
  const gen = generation;
  const seq = (hubNetworkSeq.get(hubId) ?? 0) + 1;
  hubNetworkSeq.set(hubId, seq);
  const updated = await b.updateHubNetwork(hubId, patch);
  if (gen === generation && seq >= (hubNetworkCommittedSeq.get(hubId) ?? 0)) {
    hubNetworkCommittedSeq.set(hubId, seq);
    // 仅合并网络字段，避免乱序旧回包抹掉新主机名，也避免后续失败请求丢弃已成功的先发回包。
    useMesh.setState((s) => ({
      hubs: s.hubs.map((item) =>
        item.hubId === hubId
          ? {
              ...item,
              lanUrls: updated.lanUrls,
              relayUrl: updated.relayUrl,
              networkMode: updated.networkMode,
            }
          : item,
      ),
    }));
  }
  return updated;
}

export const notificationsEnabled = () => bridge?.notificationsEnabled?.() ?? Promise.resolve(true);

export const openNotificationSettings = () =>
  bridge?.openNotificationSettings?.() ?? Promise.resolve();

export const isIgnoringBatteryOptimizations = () =>
  bridge ? bridge.isIgnoringBatteryOptimizations() : Promise.resolve(true);

export const requestIgnoreBatteryOptimizations = () =>
  bridge
    ? bridge.requestIgnoreBatteryOptimizations().catch((err) => {
        reportError(err);
      })
    : Promise.resolve();

export const subscribeHostResume = (handler: () => void) =>
  bridge ? bridge.onHostResume(handler) : registerHostResume(handler);

export const requestCamera = () => (bridge ? bridge.requestCamera() : Promise.resolve(true));

export const canOpenLocalPath = () => Boolean(bridge?.openLocalPath);
export const canOpenWorkspaceEditor = () => Boolean(bridge?.openWorkspaceEditor);
export const canDiagnoseHubNetwork = () => Boolean(bridge?.diagnoseHubNetwork);

export async function diagnoseHubNetwork(hubId: string): Promise<HubNetworkDiagnostics | null> {
  if (!bridge?.diagnoseHubNetwork) return null;
  try {
    return await bridge.diagnoseHubNetwork(hubId);
  } catch (err) {
    reportError(err);
    return null;
  }
}

export const saveNativeFile = (input: SaveFileInput): Promise<string | null> =>
  bridge?.saveFile ? bridge.saveFile(input) : Promise.resolve(null);

export const writeNativeClipboard = (text: string): Promise<boolean | null> =>
  bridge?.writeClipboard ? bridge.writeClipboard(text) : Promise.resolve(null);

export const canNativeHtmlPreview = () => Boolean(bridge?.registerHtmlPreview);

/** 向宿主隔离 HTML 预览协议注册一次性文档，返回预览地址与幂等释放函数。 */
export async function createNativeHtmlPreview(
  html: string,
): Promise<{ url: string; release: () => void } | null> {
  const current = bridge;
  if (!current?.registerHtmlPreview) return null;
  const handle = await current.registerHtmlPreview(html);
  let released = false;
  return {
    url: handle.url,
    release: () => {
      if (released) return;
      released = true;
      void current.revokeHtmlPreview?.(handle.id).catch(() => undefined);
    },
  };
}

/** 使用系统默认浏览器打开外部 HTTP(S) 链接（阻断控制字符、内嵌凭证与无效主机名）。 */
export function openExternalUrl(url: string) {
  const u = parseSafeHttpUrl(url);
  if (!u) return;
  if (!bridge) window.open(u.href, "_blank", "noopener,noreferrer");
  else void bridge.openExternal(u.href).catch(reportError);
}

/** 在系统文件管理器中打开同机 Hub 数据目录或选中其中文件。 */
export function openLocalPath(path: string) {
  const clean = path.trim();
  if (!clean || !bridge?.openLocalPath) return;
  void bridge.openLocalPath(clean).catch(reportError);
}

export function openWorkspaceEditor(sessionId: string, filePath?: string, line?: number) {
  const hubId = useMesh.getState().hubId;
  if (hubId && bridge?.openWorkspaceEditor) {
    const req =
      line !== undefined
        ? bridge.openWorkspaceEditor(hubId, sessionId, filePath, line)
        : bridge.openWorkspaceEditor(hubId, sessionId, filePath);
    void req.catch(reportError);
  }
}
