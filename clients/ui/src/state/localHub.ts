// 同机 Hub 生命周期与本机登录自启状态（只经由 ClientBridge 契约与宿主通信，不触碰协作逻辑）。

import { create } from "zustand";
import type { ClientBridge, HubEntry, LocalHubStatus } from "../bridge/interface";
import { fail } from "./errors";
import { useMesh } from "./store";

const EMPTY_LOCAL_HUB: LocalHubStatus = { supported: false, running: false, pairingCode: null };

export interface LocalHubDeps {
  bridge: ClientBridge;
  connectHub: (hubId: string) => Promise<void>;
  stopHub: () => Promise<void>;
}

let deps: LocalHubDeps | null = null;
let bridgeGen = 0;

/** 本机登录自启的桥接能力与写入状态（独立于 localHubBusy，避免误触重启/离线横幅文案）。 */
export const useLocalHubAutoStartState = create<{ busy: boolean; hasSetter: boolean }>()(() => ({
  busy: false,
  hasSetter: false,
}));

/** 绑定当前连接周期的通信桥，返回解绑函数（重复绑定或解绑时自动作废旧周期回包）。 */
export function bindLocalHub(next: LocalHubDeps): () => void {
  deps = next;
  const gen = (bridgeGen += 1);
  useMesh.setState({ localHub: EMPTY_LOCAL_HUB });
  useLocalHubAutoStartState.setState({
    busy: false,
    hasSetter: Boolean(
      next.bridge.capabilities.canStartLocalHub && next.bridge.setLocalHubAutoStart,
    ),
  });
  return () => {
    if (gen === bridgeGen) {
      bridgeGen += 1;
      deps = null;
      useLocalHubAutoStartState.setState({ busy: false, hasSetter: false });
    }
  };
}

function requireLocalDeps(): LocalHubDeps {
  if (!deps) throw new Error("通信桥未就绪");
  return deps;
}

/** 当前宿主与通信桥是否暴露本机登录自启写入能力。 */
export function canSetLocalHubAutoStart(): boolean {
  return Boolean(deps?.bridge.capabilities.canStartLocalHub && deps.bridge.setLocalHubAutoStart);
}

/** 订阅本机登录自启的明确支持状态、当前开关值与写入中状态（只读，不触发写入或启动）。 */
export function useLocalHubAutoStart(): { supported: boolean; enabled: boolean; busy: boolean } {
  const localHub = useMesh((s) => s.localHub);
  const hasSetter = useLocalHubAutoStartState((s) => s.hasSetter);
  const busy = useLocalHubAutoStartState((s) => s.busy);
  const supported = hasSetter && localHub.supported && localHub.autoStartSupported === true;
  return { supported, enabled: localHub.autoStartEnabled === true, busy };
}

/** 重新查询同机 Hub 是否在运行及本机登录自启状态（只读，不启动服务也不改登录项）。 */
export async function refreshLocalHub(): Promise<void> {
  const current = deps;
  const gen = bridgeGen;
  if (!current) return;
  if (!current.bridge.capabilities.canStartLocalHub) {
    useMesh.setState({ localHub: EMPTY_LOCAL_HUB });
    return;
  }
  const status = await current.bridge.localHubStatus();
  if (gen === bridgeGen) useMesh.setState({ localHub: status });
}

/** 本 Link 还没有任何 Hub、而同机 Hub 正在等待首次配对时，用首次配对码把本 Link 配对上。 */
export async function adoptLocalHub(): Promise<HubEntry[]> {
  const { bridge } = requireLocalDeps();
  const code = useMesh.getState().localHub.pairingCode;
  if (!code) return [];
  await bridge.pairHub(code);
  return bridge.listHubs();
}

/** 显式开启或关闭同机 Hub 登录自启（绝不启动或停止 Hub，仅在宿主确认后写回 useMesh.localHub）。 */
export async function setLocalHubAutoStart(enabled: boolean): Promise<LocalHubStatus | null> {
  const current = deps;
  const gen = bridgeGen;
  const setter = current?.bridge.setLocalHubAutoStart;
  if (!current || !current.bridge.capabilities.canStartLocalHub || !setter) {
    throw fail("unsupported", "当前平台不支持设置登录时启动 Hub");
  }
  if (useLocalHubAutoStartState.getState().busy) return null;
  useLocalHubAutoStartState.setState({ busy: true });
  try {
    const next = await setter(enabled);
    if (gen !== bridgeGen) return null;
    useMesh.setState({ localHub: next });
    return next;
  } finally {
    if (gen === bridgeGen) useLocalHubAutoStartState.setState({ busy: false });
  }
}

/** 启动同机 Hub：本 Link 还没有 Hub 时顺带完成首次配对，否则立即重连当前 Hub（不等重连退避）。 */
export async function startLocalHub() {
  const current = requireLocalDeps();
  useMesh.setState({ localHubBusy: true });
  try {
    await current.bridge.startLocalHub();
    await refreshLocalHub();
    const { hubs, hubId } = useMesh.getState();
    if (hubId) {
      await current.connectHub(hubId);
      return;
    }
    const adopted = hubs.length > 0 ? hubs : await adoptLocalHub();
    useMesh.setState({ hubs: adopted });
    if (adopted[0]) await current.connectHub(adopted[0].hubId);
  } finally {
    useMesh.setState({ localHubBusy: false });
  }
}

/** 优雅停止旧版同机 Hub，确认进程退出后以最新内嵌版本重新拉起并重连。 */
export async function restartLocalHub() {
  const current = requireLocalDeps();
  useMesh.setState({ localHubBusy: true });
  try {
    await current.stopHub();
    const deadline = Date.now() + 5_000;
    while (Date.now() < deadline) {
      const status = await current.bridge.localHubStatus();
      if (!status.running) break;
      await new Promise<void>((resolve) => window.setTimeout(resolve, 100));
    }
    await current.bridge.startLocalHub();
    await refreshLocalHub();
    const hubId = useMesh.getState().hubId;
    if (hubId) await current.connectHub(hubId);
  } finally {
    useMesh.setState({ localHubBusy: false });
  }
}
