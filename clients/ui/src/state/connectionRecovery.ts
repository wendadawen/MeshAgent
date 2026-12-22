// 连接周期内的时间线与实时态恢复辅助（切 Hub、重连恢复、漏帧降级与序号回退重置）。

import type { CollabTurnEventsState } from "./collabModel";
import { clearCollabRefreshes } from "./collabRefresh";
import { clearHubFlights } from "./hubSync";
import { clearQueueHeld } from "./queueMeta";
import { clearSessionMergeState, EMPTY_LIVE_STATE, loadingBuffers, useMesh } from "./store";
import { forgetTimelines } from "./timelineCache";
import type { Timeline } from "./types";

function mapTimelines(
  source: Record<string, Timeline>,
  update: (tl: Timeline) => Timeline | null,
): Record<string, Timeline> | null {
  let changed = false;
  const next: Record<string, Timeline> = {};
  for (const [id, tl] of Object.entries(source)) {
    const updated = update(tl);
    if (updated) {
      changed = true;
      next[id] = updated;
    } else {
      next[id] = tl;
    }
  }
  return changed ? next : null;
}

/** 同 Hub 递增 epoch 时复位所有在途分页与协作事件加载态，避免旧请求因代际过期永久卡死。 */
export function resetInFlightLoadingStates() {
  loadingBuffers.clear();
  useMesh.setState((s) => {
    const timelines = mapTimelines(s.timelines, (tl) =>
      tl.loadingMore || tl.loadEarlierFailed
        ? { ...tl, loadingMore: false, loadEarlierFailed: false }
        : null,
    );
    let collabChanged = false;
    const collabTurnEvents: Record<string, CollabTurnEventsState> = {};
    for (const [key, item] of Object.entries(s.collabTurnEvents)) {
      if (item.loading) {
        collabChanged = true;
        collabTurnEvents[key] = { ...item, loading: false };
      } else {
        collabTurnEvents[key] = item;
      }
    }
    if (!timelines && !collabChanged) return s;
    return {
      ...(timelines ? { timelines } : {}),
      ...(collabChanged ? { collabTurnEvents } : {}),
    };
  });
}

/** 重连恢复时清除会话首屏与向前翻页失败标记，并递增加载代际号触发自动补拉。 */
export function clearLoadFailuresOnReconnect() {
  useMesh.setState((s) => {
    const timelines = mapTimelines(s.timelines, (tl) =>
      tl.loadEarlierFailed ? { ...tl, loadEarlierFailed: false } : null,
    );
    return {
      ...(timelines ? { timelines } : {}),
      sessionLoadErrors: {},
      sessionLoadGen: s.sessionLoadGen + 1,
    };
  });
}

/** 漏帧恢复时原地保留旧画面（禁止闪白清空），仅使加载态失效并复位队列/计时瞬态，待后台静默重拉后原子替换。 */
export function markLiveStateStaleForRecovery(discardPendingBatch: () => void) {
  discardPendingBatch();
  clearCollabRefreshes();
  loadingBuffers.clear();
  forgetTimelines();
  clearQueueHeld();
  useMesh.setState((s) => {
    const timelines = mapTimelines(s.timelines, (tl) => ({
      ...tl,
      loaded: false,
      loadingMore: false,
      loadEarlierFailed: false,
    }));
    const collabDirty = { ...s.collabDirty };
    for (const parentId of Object.keys(s.collabs)) {
      if (s.timelines[parentId]) collabDirty[parentId] = true;
    }
    return {
      ...(timelines ? { timelines } : {}),
      queues: {},
      runStartedAt: {},
      collabDirty,
      sessionLoadErrors: {},
      sessionLoadGen: s.sessionLoadGen + 1,
      liveRefreshing: true,
    };
  });
}

/** 当事件流游标不可信（服务端序号倒退）时，统一清空实时时间线并触发重拉。 */
export function invalidateLiveState(
  discardPendingBatch: () => void,
  options: { resetSessions?: boolean; nextLastSeq?: number } = {},
) {
  discardPendingBatch();
  clearCollabRefreshes();
  if (options.resetSessions) clearHubFlights();
  loadingBuffers.clear();
  forgetTimelines();
  clearQueueHeld();
  if (options.resetSessions) clearSessionMergeState();
  useMesh.setState((s) => ({
    ...EMPTY_LIVE_STATE,
    sessionLoadGen: s.sessionLoadGen + 1,
    ...(options.resetSessions ? { sessions: [] } : {}),
    ...(options.nextLastSeq !== undefined ? { lastSeq: options.nextLastSeq } : {}),
  }));
}
