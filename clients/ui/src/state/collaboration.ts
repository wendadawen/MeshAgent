// 对话内协作按轮只读回放与全量中断动作（纯域归约位于 collabModel.ts，避免与 store.ts 形成循环依赖）。

import { collabTurnKey, EMPTY_TURN_EVENTS } from "./collabModel";
import { errorText, toError } from "./errors";
import { currentHubEpoch, expectReply, invoke, isHubEpoch, runEpoch } from "./rpc";
import { useMesh } from "./store";
import { cacheCollabPage } from "./timeline";

export {
  applyCollabTurnUpdated,
  canInterruptAll,
  canInterruptChild,
  childState,
  collabTurnKey,
  commitCollabSnapshot,
  dropRunningCollabDetails,
  EMPTY_COLLAB,
  EMPTY_TURN_EVENTS,
  isChildSettledAndHandled,
  isCollabAllSettledAndHandled,
  isCollabChild,
  mergeCollabSnapshot,
  partitionCollabChildren,
  patchCollabOnSessionUpdated,
  summarizeCollab,
  type ChildState,
  type CollabTurnEventsState,
} from "./collabModel";
export { refreshCollabIfDirty } from "./collabRefresh";

let reqSeq = 0;

/** 展开轮次时按 Hub+父子+轮次只读拉取过程事件（绝不消费 handled_at 或触发命令）。 */
export async function loadCollabTurnEvents(
  parentId: string,
  childId: string,
  turnId: string,
  options: { more?: boolean; force?: boolean } = {},
) {
  const epoch = currentHubEpoch();
  const state = useMesh.getState();
  const hubId = state.hubId;
  if (!hubId || state.connection.state !== "connected") return;
  const key = collabTurnKey(hubId, parentId, childId, turnId);
  const existing = state.collabTurnEvents[key];
  if (existing?.loading) return;
  const afterSeq = options.more
    ? existing?.hasMore
      ? (existing.events.at(-1)?.seq ?? null)
      : null
    : null;
  if (options.more ? afterSeq === null : !options.force && existing?.loaded) return;

  const reqId = (reqSeq += 1);
  useMesh.setState((s) => {
    const cur = s.collabTurnEvents[key];
    return {
      collabTurnEvents: {
        ...s.collabTurnEvents,
        [key]: {
          events: cur?.events ?? [],
          hasMore: cur?.hasMore ?? false,
          loading: true,
          loaded: cur?.loaded ?? false,
          error: null,
          reqId,
          stale: false,
        },
      },
    };
  });
  try {
    const raw = await invoke({
      type: "get_collab_turn_events",
      parent_id: parentId,
      child_id: childId,
      turn_id: turnId,
      ...(afterSeq !== null ? { after_seq: afterSeq } : {}),
    });
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return;
    const reply = expectReply(raw, "collab_turn_events");
    const owned = reply.events.filter((e) => !e.session_id || e.session_id === childId);
    useMesh.setState((s) => {
      const cur = s.collabTurnEvents[key];
      if (cur?.reqId !== reqId) return s;
      const previous = options.more ? cur.events : EMPTY_TURN_EVENTS;
      const cursor = previous.at(-1)?.seq ?? 0;
      // Hub 按序返回增量；仅在新页自身乱序时做局部排序。重复游标不重放。
      if (owned.some((e, i) => i > 0 && e.seq < owned[i - 1]!.seq))
        owned.sort((a, b) => a.seq - b.seq);
      const extra = owned.filter((e, i) => e.seq > cursor && e.seq !== owned[i - 1]?.seq);
      const events = extra.length ? previous.concat(extra) : previous;
      if (extra.length) cacheCollabPage(events, previous, extra);
      return {
        collabTurnEvents: {
          ...s.collabTurnEvents,
          [key]: {
            events,
            hasMore: reply.has_more && extra.length > 0,
            loading: false,
            loaded: !cur.stale,
            error: null,
            reqId,
            stale: false,
          },
        },
      };
    });
  } catch (err) {
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return;
    const message = errorText(toError(err));
    useMesh.setState((s) => {
      const cur = s.collabTurnEvents[key];
      return cur?.reqId === reqId
        ? {
            collabTurnEvents: {
              ...s.collabTurnEvents,
              [key]: { ...cur, loading: false, error: message },
            },
          }
        : s;
    });
  } finally {
    useMesh.setState((s) => {
      const cur = s.collabTurnEvents[key];
      if (!cur || !cur.loading || cur.reqId !== reqId) return s;
      return {
        collabTurnEvents: {
          ...s.collabTurnEvents,
          [key]: { ...cur, loading: false },
        },
      };
    });
  }
}

export function interruptAll(sessionId: string): Promise<boolean> {
  if (!useMesh.getState().hubId) return Promise.resolve(false);
  return runEpoch(async () => {
    expectReply(await invoke({ type: "interrupt_session_all", session_id: sessionId }), "ok");
    return true;
  }, false);
}
