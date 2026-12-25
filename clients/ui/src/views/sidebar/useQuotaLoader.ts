// 额度加载共用钩子：模块级共享在途请求与加载态，去重并发启动拉取与重复报错，离线/切 Hub 自动重置代际。

import { useCallback, useEffect, useSyncExternalStore } from "react";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { refreshQuotas } from "../../state/hubActions";
import { useMesh } from "../../state/store";

let sharedSeq = 0;
let sharedLoading = false;
let inFlight: { promise: Promise<void>; hubId: string | null; epoch: number } | null = null;
const listeners = new Set<() => void>();

function emitLoading(next: boolean) {
  if (sharedLoading === next) return;
  sharedLoading = next;
  for (const listener of listeners) listener();
}

function resetSharedLoader() {
  sharedSeq += 1;
  inFlight = null;
  emitLoading(false);
}

function subscribeLoading(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
    if (listeners.size === 0) resetSharedLoader();
  };
}

function getLoadingSnapshot() {
  return sharedLoading;
}

function runSharedReload(): Promise<void> {
  const state = useMesh.getState();
  if (state.connection.state !== "connected") return Promise.resolve();
  const hubId = state.hubId;
  const epoch = currentHubEpoch();
  if (inFlight && inFlight.hubId === hubId && inFlight.epoch === epoch) {
    return inFlight.promise;
  }
  const seq = (sharedSeq += 1);
  emitLoading(true);
  const promise = Promise.resolve(refreshQuotas()).finally(() => {
    if (sharedSeq !== seq) return;
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) {
      inFlight = null;
      emitLoading(false);
      return;
    }
    inFlight = null;
    emitLoading(false);
  });
  inFlight = { promise, hubId, epoch };
  return promise;
}

export function useQuotaLoader(options: { onlyWhenEmpty: boolean }) {
  const { onlyWhenEmpty } = options;
  const hubId = useMesh((s) => s.hubId);
  const online = useMesh((s) => s.connection.state === "connected");
  const loading = useSyncExternalStore(subscribeLoading, getLoadingSnapshot);

  const reload = useCallback(() => runSharedReload(), []);

  useEffect(() => {
    if (!online) {
      resetSharedLoader();
      return;
    }
    if (inFlight && inFlight.hubId !== hubId) {
      resetSharedLoader();
    }
    if (!onlyWhenEmpty || useMesh.getState().quotas.length === 0) {
      void runSharedReload();
    }
  }, [hubId, online, onlyWhenEmpty]);

  return { online, loading, reload };
}
