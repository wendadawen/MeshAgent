// 同机 Hub 无状态辅助函数：不持有通信桥或额外状态源，全部状态仍归 useMesh.localHub 与 connection.ts。

import type { ClientBridge, HubEntry, LocalHubStatus } from "../bridge/interface";
import { fail } from "./errors";
import { useMesh } from "./store";

export const EMPTY_LOCAL_HUB: LocalHubStatus = {
  supported: false,
  running: false,
  pairingCode: null,
  nodeId: null,
  canQuickConnect: false,
};

export function isOnThisMachine(hub: HubEntry | undefined): boolean {
  const { nodeId } = useMesh.getState().localHub;
  return Boolean(nodeId && nodeId === hub?.hubId);
}

function recordLocalHub(status: LocalHubStatus) {
  // 停机时发现文件已删除，保留本次运行中确认过的节点，供启动入口判断归属。
  useMesh.setState(({ localHub }) => ({
    localHub:
      status.running || !status.supported
        ? status
        : { ...status, nodeId: status.nodeId ?? localHub.nodeId },
  }));
}

/** 重新查询同机 Hub 是否在运行（Hub 可能被某个 Link 停止或自行退出）。 */
export async function refreshLocalHubStatus(
  b: ClientBridge | null,
  isCurrent: () => boolean,
): Promise<void> {
  if (!b) return;
  if (!b.capabilities.canStartLocalHub) {
    if (isCurrent()) useMesh.setState({ localHub: EMPTY_LOCAL_HUB });
    return;
  }
  try {
    const status = await b.localHubStatus();
    if (isCurrent()) recordLocalHub(status);
  } catch {
    // 查询失败保留上次状态，避免打断启动或重启。
  }
}

/** 本 Link 还没有任何 Hub 时，优先使用首次配对码；否则在支持同机密钥直连时免粘贴一键接入。 */
export async function adoptLocalHubWith(b: ClientBridge): Promise<HubEntry[]> {
  const { pairingCode, canQuickConnect } = useMesh.getState().localHub;
  if (pairingCode) {
    await b.pairHub(pairingCode);
    return b.listHubs();
  }
  if (canQuickConnect && b.pairLocalHub) {
    await b.pairLocalHub();
    return b.listHubs();
  }
  return [];
}

async function runLocalHubLifecycle(
  b: ClientBridge,
  connectHub: (hubId: string) => Promise<void>,
  isCurrent: () => boolean,
  beforeStart?: () => Promise<void>,
  adoptWhenEmpty = false,
): Promise<void> {
  if (useMesh.getState().localHubBusy) return;
  const originHubId = useMesh.getState().hubId;
  useMesh.setState({ localHubBusy: true });
  try {
    if (beforeStart) {
      await beforeStart();
      if (!isCurrent()) return;
    }
    await b.startLocalHub();
    if (!isCurrent()) return;
    await refreshLocalHubStatus(b, isCurrent);
    if (!isCurrent()) return;
    const { hubs, hubId } = useMesh.getState();
    if (originHubId) {
      if (hubId === originHubId) await connectHub(originHubId);
      return;
    }
    if (!adoptWhenEmpty || hubId) return;
    const adopted = hubs.length > 0 ? hubs : await adoptLocalHubWith(b);
    if (!isCurrent()) return;
    useMesh.setState({ hubs: adopted });
    if (adopted[0] && !useMesh.getState().hubId) await connectHub(adopted[0].hubId);
  } catch (err) {
    if (isCurrent()) await refreshLocalHubStatus(b, isCurrent);
    throw err;
  } finally {
    if (isCurrent()) useMesh.setState({ localHubBusy: false });
  }
}

/** 启动同机 Hub：本 Link 还没有 Hub 时顺带完成首次配对，否则仅在仍停留在原 Hub 时立即重连。 */
export function startLocalHubWith(
  b: ClientBridge,
  connectHub: (hubId: string) => Promise<void>,
  isCurrent: () => boolean,
): Promise<void> {
  return runLocalHubLifecycle(b, connectHub, isCurrent, undefined, true);
}

/** 等待旧 Hub 优雅停服的预算（对齐服务端 16s 停机上限并留出余量）。 */
const STOP_WAIT_MS = 18_000;

/** 优雅停止旧版同机 Hub，确认进程退出后以最新内嵌版本重新拉起，仅当仍停留原 Hub 时重连。 */
export function restartLocalHubWith(
  b: ClientBridge,
  stopHub: () => Promise<void>,
  connectHub: (hubId: string) => Promise<void>,
  isCurrent: () => boolean,
): Promise<void> {
  return runLocalHubLifecycle(b, connectHub, isCurrent, async () => {
    const { hubId, localHub } = useMesh.getState();
    if (!hubId || !localHub.running || hubId !== localHub.nodeId) {
      throw fail("local_hub_start_failed", "只能重启本机 Hub");
    }
    await stopHub();
    if (!isCurrent()) return;
    const deadline = Date.now() + STOP_WAIT_MS;
    while (Date.now() < deadline && isCurrent()) {
      const status = await b.localHubStatus();
      if (!isCurrent()) return;
      if (status.nodeId && status.nodeId !== hubId) {
        throw fail("local_hub_start_failed", "本机 Hub 已更换，已中止重启");
      }
      if (!status.running) {
        // 停服确认后立即同步 running=false，防止随后 startLocalHub 失败时 UI 隐藏「启动」恢复按钮。
        recordLocalHub(status);
        return;
      }
      await new Promise<void>((resolve) => window.setTimeout(resolve, 100));
    }
    if (isCurrent()) {
      throw fail("local_hub_start_failed", "同机 Hub 未在时限内退出，已中止重启");
    }
  });
}
