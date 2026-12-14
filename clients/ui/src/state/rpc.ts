// 通信桥单例、Hub 代际号守卫与底层 RPC 调用：解开 connection / hubSync / collaboration 之间的循环依赖。

import type { ClientBridge, HubEntry, HubNetworkPatch } from "../bridge/interface";
import type { Command, Reply } from "../protocol";
import { fail } from "./errors";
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
