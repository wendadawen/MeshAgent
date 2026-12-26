// 排队队列搁置态与序号水位切片（零状态层依赖，防止 state/ 模块环依赖，并拦截 16ms 批处理旧事件倒灌）。

import { create } from "zustand";

interface QueueMetaState {
  held: Record<string, boolean>;
}

const useQueueMetaStore = create<QueueMetaState>()(() => ({
  held: {},
}));

const queueSeqBySession = new Map<string, number>();

/** 读取指定会话当前已生效的队列快照序号水位。 */
export function getQueueSeq(sessionId: string): number {
  return queueSeqBySession.get(sessionId) ?? 0;
}

/** 判断指定会话的 `queue_updated` 事件序号是否新于已提交快照（seq=0 视为瞬态直通）。 */
export function isFreshQueueSeq(sessionId: string, seq: number): boolean {
  if (seq <= 0) return true;
  const prev = queueSeqBySession.get(sessionId) ?? 0;
  return seq > prev;
}

/** 记录会话已生效的队列快照序号水位。 */
export function recordQueueSeq(sessionId: string, seq: number) {
  if (seq <= 0) return;
  const prev = queueSeqBySession.get(sessionId) ?? 0;
  if (seq > prev) queueSeqBySession.set(sessionId, seq);
}

/** 同步读取指定会话的排队队列当前是否处于搁置态（供非 React 状态模块使用）。 */
export function isQueueHeld(sessionId: string): boolean {
  return Boolean(useQueueMetaStore.getState().held[sessionId]);
}

/** 读取指定会话的排队队列当前是否处于搁置态。 */
export function useQueueHeld(sessionId: string): boolean {
  return useQueueMetaStore((s) => Boolean(s.held[sessionId]));
}

export function setQueueHeld(sessionId: string, held: boolean, seq = 0) {
  if (seq > 0) {
    if (!isFreshQueueSeq(sessionId, seq)) return;
    recordQueueSeq(sessionId, seq);
  }
  useQueueMetaStore.setState((s) => {
    const prev = Boolean(s.held[sessionId]);
    if (prev === held) return s;
    if (!held) {
      const { [sessionId]: _removed, ...rest } = s.held;
      return { held: rest };
    }
    return { held: { ...s.held, [sessionId]: true } };
  });
}

/** 在 `useMesh.setState` 提交完成后批量同步多个会话的搁置态，避免 updater 内跨 store 撕裂。 */
export function applyQueueHeldUpdates(updates: ReadonlyArray<{ sid: string; held: boolean }>) {
  if (updates.length === 0) return;
  useQueueMetaStore.setState((s) => {
    let next = s.held;
    for (const { sid, held } of updates) {
      const prev = Boolean(next[sid]);
      if (prev === held) continue;
      if (next === s.held) next = { ...s.held };
      if (held) next[sid] = true;
      else delete next[sid];
    }
    return next === s.held ? s : { held: next };
  });
}

/** 清理单个会话的搁置态与序号水位（供归档/删除会话时调用）。 */
export function clearQueueSession(sessionId: string) {
  queueSeqBySession.delete(sessionId);
  useQueueMetaStore.setState((s) => {
    if (!Object.prototype.hasOwnProperty.call(s.held, sessionId)) return s;
    const { [sessionId]: _removed, ...rest } = s.held;
    return { held: rest };
  });
}

/** 裁剪不在存活集合内的会话队列搁置态与序号水位，避免长期泄漏与同 ID 重建吞低序号。 */
export function pruneQueueMeta(keepSessionIds: ReadonlySet<string>) {
  for (const sid of Array.from(queueSeqBySession.keys())) {
    if (!keepSessionIds.has(sid)) queueSeqBySession.delete(sid);
  }
  useQueueMetaStore.setState((s) => {
    let changed = false;
    const next: Record<string, boolean> = {};
    for (const [sid, held] of Object.entries(s.held)) {
      if (keepSessionIds.has(sid)) next[sid] = held;
      else changed = true;
    }
    return changed ? { held: next } : s;
  });
}

export function clearQueueHeld() {
  queueSeqBySession.clear();
  useQueueMetaStore.setState((s) => (Object.keys(s.held).length ? { held: {} } : s));
}
