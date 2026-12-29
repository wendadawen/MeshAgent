// 同 Agent 模型切换乐观态与连点合并：点击立即反馈，在途仅保留最新选择，失败自动无损回退。

import { create } from "zustand";
import { reportActionError } from "./errors";
import { claimSyncSeq, nextSyncSeq } from "./hubSync";
import { rememberModelPref, toModelPref } from "./modelPrefs";
import { currentHubEpoch, expectReply, invoke, isHubEpoch } from "./rpc";
import { sessionById } from "./sessionIndex";
import { upsertFreshSession } from "./sessionIndex";
import { useMesh } from "./store";

interface PendingModelSelection {
  model: string;
  effort: string | null;
  fast: boolean;
  thinking: boolean;
  context_tier: string | null;
}

interface PendingModelRequest {
  model: string;
  effort: string | null;
  fast: boolean;
  thinking: boolean;
  contextTier?: string | null;
}

interface ModelSwitchSlot {
  epoch: number;
  seq: number;
  latest: PendingModelRequest | null;
  running: Promise<void> | null;
}

const usePendingModels = create<{ bySession: Record<string, PendingModelSelection> }>(() => ({
  bySession: {},
}));

const slots = new Map<string, ModelSwitchSlot>();
const actionSeqBySession = new Map<string, number>();

function nextActionSeq(sessionId: string): number {
  const next = (actionSeqBySession.get(sessionId) ?? 0) + 1;
  actionSeqBySession.set(sessionId, next);
  return next;
}

/** 记录跨 Agent 切换发起序号，用于判断返回时是否已被后发的模型/Agent 切换覆盖。 */
export function beginModelAction(sessionId: string): number {
  return nextActionSeq(sessionId);
}

/** 判断指定会话的某个模型/Agent 切换请求是否仍为最新意图。 */
export function isModelActionCurrent(sessionId: string, seq: number): boolean {
  return (actionSeqBySession.get(sessionId) ?? 0) === seq;
}

function setPendingEntry(sessionId: string, entry: PendingModelSelection) {
  usePendingModels.setState((s) => ({
    bySession: { ...s.bySession, [sessionId]: entry },
  }));
}

function dropPendingEntry(sessionId: string) {
  usePendingModels.setState((s) => {
    if (!(sessionId in s.bySession)) return s;
    const { [sessionId]: _removed, ...rest } = s.bySession;
    return { bySession: rest };
  });
}

/** 订阅指定会话的在途模型乐观覆盖（仅该会话切换瞬间更新，不牵连其他会话或消息流）。 */
export function usePendingModel(sessionId: string | null): PendingModelSelection | undefined {
  return usePendingModels((s) => (sessionId ? s.bySession[sessionId] : undefined));
}

/** 作废指定会话的在途同 Agent 模型切换（供跨 Agent 切换成功后调用，防迟到回包覆写或误杀后发请求）。 */
export function clearPendingModel(sessionId: string, ifNotOlderThanSeq?: number) {
  const slot = slots.get(sessionId);
  if (slot) {
    if (ifNotOlderThanSeq !== undefined && slot.seq > ifNotOlderThanSeq) return;
    slot.seq = nextActionSeq(sessionId);
    slot.latest = null;
  }
  dropPendingEntry(sessionId);
}

/** 切 Hub 或重连重置时清空全部乐观态与在途合并槽。 */
export function clearAllPendingModels() {
  for (const slot of slots.values()) {
    slot.seq += 1;
    slot.latest = null;
  }
  slots.clear();
  actionSeqBySession.clear();
  if (Object.keys(usePendingModels.getState().bySession).length > 0) {
    usePendingModels.setState({ bySession: {} });
  }
}

function buildPendingSelection(sessionId: string, req: PendingModelRequest): PendingModelSelection {
  const curPending = usePendingModels.getState().bySession[sessionId];
  const existing = sessionById(useMesh.getState().sessions, sessionId);
  const prevModel = curPending?.model ?? existing?.model;
  const prevTier = curPending ? curPending.context_tier : (existing?.context_tier ?? null);
  const context_tier =
    req.contextTier !== undefined
      ? req.contextTier || null
      : prevModel === req.model
        ? prevTier
        : null;
  return {
    model: req.model,
    effort: req.effort,
    fast: req.fast,
    thinking: req.thinking,
    context_tier,
  };
}

async function drainSlot(sessionId: string, slot: ModelSwitchSlot): Promise<void> {
  try {
    while (slot.latest !== null && isHubEpoch(slot.epoch) && slots.get(sessionId) === slot) {
      const req = slot.latest;
      const sentSeq = slot.seq;
      slot.latest = null;
      try {
        const reply = expectReply(
          await invoke({
            type: "set_session_model",
            session_id: sessionId,
            model: req.model,
            effort: req.effort,
            fast: req.fast,
            thinking: req.thinking,
            ...(req.contextTier !== undefined ? { context_tier: req.contextTier ?? "" } : {}),
          }),
          "session",
        );
        if (!isHubEpoch(slot.epoch) || slots.get(sessionId) !== slot) return;
        // 在途期间已有更新点击或被跨 Agent 切换作废：丢弃旧回包，直接继续同步最新目标。
        if (slot.seq !== sentSeq) continue;
        const { type: _type, ...updated } = reply;
        const pref = toModelPref(updated);
        const curState = useMesh.getState();
        const nextSessions = upsertFreshSession(curState.sessions, updated);
        if (nextSessions !== curState.sessions) {
          if (pref) claimSyncSeq("modelPrefs", nextSyncSeq());
          useMesh.setState((s) => {
            const latestSessions = upsertFreshSession(s.sessions, updated);
            if (latestSessions === s.sessions) return s;
            return {
              sessions: latestSessions,
              ...(pref
                ? { modelPrefs: rememberModelPref(s.modelPrefs, updated.provider, pref) }
                : {}),
            };
          });
        }
        if (slot.seq === sentSeq && slots.get(sessionId) === slot) {
          dropPendingEntry(sessionId);
        }
      } catch (err) {
        if (!isHubEpoch(slot.epoch) || slots.get(sessionId) !== slot) return;
        // 已被更新选择覆盖的失败静默跳过，由最新选择决定最终结果；末次失败自动回退并提示。
        if (slot.seq !== sentSeq) continue;
        dropPendingEntry(sessionId);
        reportActionError(err);
      }
    }
  } finally {
    if (slots.get(sessionId) === slot && slot.latest === null) {
      slots.delete(sessionId);
    }
  }
}

/** 切换同 Agent 会话模型与参数：立即写入本地乐观态并按会话串行合并快速连点。 */
export function setModel(
  sessionId: string,
  model: string,
  effort: string | null,
  fast: boolean,
  thinking: boolean,
  contextTier?: string | null,
): Promise<void> {
  const epoch = currentHubEpoch();
  const req: PendingModelRequest = { model, effort, fast, thinking, contextTier };
  setPendingEntry(sessionId, buildPendingSelection(sessionId, req));

  let slot = slots.get(sessionId);
  if (!slot || slot.epoch !== epoch) {
    if (slot) {
      slot.seq = nextActionSeq(sessionId);
      slot.latest = null;
    }
    slot = { epoch, seq: 0, latest: null, running: null };
    slots.set(sessionId, slot);
  }
  slot.seq = nextActionSeq(sessionId);
  slot.latest = req;
  if (!slot.running) {
    const active = slot;
    const task = drainSlot(sessionId, active).finally(() => {
      if (active.running === task) active.running = null;
    });
    active.running = task;
    return task;
  }
  return slot.running;
}
