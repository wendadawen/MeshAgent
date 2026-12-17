// 通信桥单例、Hub 代际号守卫、底层 RPC 与无状态宿主能力代理：解开 connection / ui / hubSync 之间的循环依赖。

import type {
  ClientBridge,
  HubEntry,
  HubNetworkPatch,
  SaveFileInput,
  WorkspaceEditor,
} from "../bridge/interface";
import type { Command, Reply } from "../protocol";
import { fail, reportError, unexpected } from "./errors";
import { parseSafeHttpUrl } from "./format";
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
};

let bridge: ClientBridge | null = null;
let generation = 0;
let hubEpoch = 0;
let hubGenSeq = 0;
let hubGenBase = 0;
const hubGen = new Map<string, number>();

export const getBridge = () => bridge;
export const setBridge = (next: ClientBridge | null) => {
  bridge = next;
};
export function requireBridge(): ClientBridge {
  if (!bridge) throw new Error("通信桥未就绪");
  return bridge;
}

export const currentGeneration = () => generation;
export const nextGeneration = () => (generation += 1);
export const isGeneration = (gen: number) => gen === generation;

export const currentHubEpoch = () => hubEpoch;
export const isHubEpoch = (epoch: number) => epoch === hubEpoch;
export const bumpHubEpoch = () => (hubEpoch += 1);

export const currentHubGen = (hubId: string | null) =>
  hubId ? (hubGen.get(hubId) ?? hubGenBase) : hubGenBase;
export const isHubGen = (hubId: string | null, gen: number) => currentHubGen(hubId) === gen;
export const bumpHubGen = (hubId: string) => hubGen.set(hubId, (hubGenSeq += 1));
export const resetHubGens = () => {
  hubGenBase = hubGenSeq += 1;
  hubGen.clear();
};

export function capabilities() {
  return bridge?.capabilities ?? DEFAULT_CAPABILITIES;
}

/** 发送指令到当前 Hub。 */
export function invoke(command: Command): Promise<Reply> {
  const hubId = useMesh.getState().hubId;
  if (!hubId || !bridge) return Promise.reject(fail("disconnected"));
  return bridge.invoke(hubId, command);
}

/** 按判别联合校验预期响应类型，失配时统一抛协议异常（配合外层 invoke 调用可保持测试 spy 透传）。 */
export function expectReply<T extends Reply["type"]>(
  reply: Reply,
  expected: T,
): Extract<Reply, { type: T }> {
  if (reply.type !== expected) throw unexpected(reply);
  return reply as Extract<Reply, { type: T }>;
}

/** 在当前 Hub 代际内执行异步任务；失败且仍处同一代际时统一上报错误并返回回落值。 */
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
    else if (isHubEpoch(epoch)) reportError(err);
    return fallback;
  }
}

export async function updateHubNetwork(hubId: string, patch: HubNetworkPatch): Promise<HubEntry> {
  const b = requireBridge();
  const gen = generation;
  const updated = await b.updateHubNetwork(hubId, patch);
  if (gen === generation) {
    useMesh.setState((s) => ({
      hubs: s.hubs.map((item) => (item.hubId === hubId ? updated : item)),
    }));
  }
  return updated;
}

export const isIgnoringBatteryOptimizations = () =>
  bridge ? bridge.isIgnoringBatteryOptimizations() : Promise.resolve(true);

export const requestIgnoreBatteryOptimizations = () =>
  bridge ? bridge.requestIgnoreBatteryOptimizations() : Promise.resolve();

export const subscribeHostResume = (handler: () => void) =>
  bridge ? bridge.onHostResume(handler) : () => undefined;

export const requestCamera = () => (bridge ? bridge.requestCamera() : Promise.resolve(true));

export const canOpenLocalPath = () => Boolean(bridge?.openLocalPath);
export const canOpenWorkspaceEditor = () => Boolean(bridge?.openWorkspaceEditor);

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

export function openWorkspaceEditor(
  sessionId: string,
  editor: WorkspaceEditor,
  relativePath?: string,
) {
  const hubId = useMesh.getState().hubId;
  if (hubId && bridge?.openWorkspaceEditor) {
    void bridge.openWorkspaceEditor(hubId, sessionId, editor, relativePath).catch(reportError);
  }
}
