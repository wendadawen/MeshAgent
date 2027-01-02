// 事件批处理刷写器与重连跳过判定（供 connection.ts 复用，单向无环）。

import type { HubConnectionState } from "../bridge/interface";
import type { EventEnvelope, HubScope, ProviderKind } from "../protocol";
import { alertBatch } from "./alertBatch";
import { refreshCollabIfDirty } from "./collabRefresh";
import { refreshAlertAway } from "./connectionRecovery";
import { probeQuotasSilent, syncHubScopes } from "./hubSync";
import * as notifyNav from "./notificationTarget";
import { announceAlerts } from "./notify";
import * as rpc from "./rpc";
import { ingest, useMesh, type MeshState, type ReconnectGrace } from "./store";
import { isStatusBusy } from "./types";

const BATCH_MS = 16;
const MAX_COALESCED_PENDING = 256;
export type BatchDrainMode = "flush" | "sync_only" | "discard";

function isCoalescableStreamDelta(envelope: EventEnvelope): boolean {
  const type = envelope?.event?.type;
  return type === "text_delta" || type === "thinking_delta";
}

/** 创建 16ms 节流事件批处理刷写器：统一派发入库、通知、协作脏补与控制面失效同步。 */
export function createEventBatcher(catchupCtrl: {
  schedule: (hubId: string | null, epoch: number) => void;
  cancel: () => void;
}) {
  const pending: EventEnvelope[] = [];
  let pendingHubId: string | null = null;
  let pendingEpoch = 0;
  let timer = 0;

  const drain = (mode: BatchDrainMode = "flush") => {
    if (timer) {
      window.clearTimeout(timer);
      timer = 0;
    }
    const batch = pending.splice(0);
    const batchHubId = pendingHubId;
    const batchEpoch = pendingEpoch;
    pendingHubId = null;
    if (mode === "discard" || batch.length === 0 || !batchHubId || !rpc.isHubEpoch(batchEpoch))
      return;
    if (useMesh.getState().hubId !== batchHubId) return;
    const scopes = new Set<HubScope>();
    const finishedProviders = new Set<ProviderKind>();
    let hasSessionUpdate = false;
    for (const env of batch) {
      if (env.event.type === "hub_invalidated") scopes.add(env.event.scope);
      if (env.event.type === "session_updated") hasSessionUpdate = true;
      if (env.event.type === "turn_finished" && env.event.ok && env.event.provider) {
        finishedProviders.add(env.event.provider);
      }
    }
    announceAlerts(
      rpc.getBridge(),
      refreshAlertAway(alertBatch.processBatch(batchHubId, batch, ingest(batch))),
    );
    if (mode === "sync_only") return;
    if (alertBatch.hasPendingCatchup(batchHubId)) catchupCtrl.schedule(batchHubId, batchEpoch);
    else catchupCtrl.cancel();
    const opened = hasSessionUpdate
      ? notifyNav.applyNotificationOnSessionsUpdated(batchHubId, batchEpoch, rpc.isHubEpoch)
      : null;
    const activeId = opened ?? useMesh.getState().activeId;
    if (activeId && useMesh.getState().collabDirty[activeId]) {
      void refreshCollabIfDirty(activeId, batchEpoch);
    }
    if (scopes.size > 0) void syncHubScopes(scopes, batchEpoch);
    for (const provider of finishedProviders) void probeQuotasSilent(batchEpoch, provider);
  };

  const enqueue = (hubId: string, envelope: EventEnvelope) => {
    if (pending.length > 0 && pendingHubId !== hubId) drain("flush");
    pending.push(envelope);
    if (!timer) {
      pendingHubId = hubId;
      pendingEpoch = rpc.currentHubEpoch();
      timer = window.setTimeout(() => drain("flush"), BATCH_MS);
    }
  };

  const enqueueBatch = (hubId: string, envelopes: EventEnvelope[]) => {
    if (!envelopes.length) return;
    if (pending.length > 0 && pendingHubId !== hubId) drain("flush");
    if (!pending.length) {
      pendingHubId = hubId;
      pendingEpoch = rpc.currentHubEpoch();
    }
    let hasBarrier = false;
    for (const envelope of envelopes) {
      pending.push(envelope);
      if (!isCoalescableStreamDelta(envelope)) hasBarrier = true;
    }
    if (hasBarrier || pending.length >= MAX_COALESCED_PENDING) {
      drain("flush");
      return;
    }
    if (!timer) {
      timer = window.setTimeout(() => drain("flush"), BATCH_MS);
    }
  };

  const flushIfMatching = (hubId: string) => {
    if (pending.length > 0 && pendingHubId === hubId) drain("flush");
  };

  const flushIfPending = () => {
    if (pending.length) drain();
  };

  return { drain, enqueue, enqueueBatch, flushIfMatching, flushIfPending };
}

/** 静默闪断宽限期且无活跃/常驻会话时信任 since_seq 跳过全量切片；其余重连必须重拉 sessions 校准。 */
export function shouldSkipSyncedOnReconnect(
  prev: HubConnectionState["state"],
  prevGrace: ReconnectGrace | null,
  seqRolledBack: boolean,
  lastSeq: number,
  prevState: Pick<MeshState, "sessions" | "collabs">,
): boolean {
  if (prev !== "reconnecting" || prevGrace === null || seqRolledBack || lastSeq <= 0) {
    return false;
  }
  const hasVolatileSession =
    prevState.sessions.some(
      (s) => !s.archived && (isStatusBusy(s.status) || s.process_alive || s.active_bg_tasks > 0),
    ) ||
    Object.values(prevState.collabs).some((list) =>
      list.some(
        (c) =>
          !c.archived && (isStatusBusy(c.status) || c.turns.some((t) => t.status === "running")),
      ),
    );
  return !hasVolatileSession;
}
