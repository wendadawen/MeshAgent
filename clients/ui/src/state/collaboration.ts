// 对话内协作按轮只读回放与全量中断动作（纯域归约位于 collabModel.ts，避免与 store.ts 形成循环依赖）。

import {
  collabTurnKey,
  EMPTY_TURN_EVENTS,
  nextCollabTurnReqId,
  type CollabTurnEventsState,
} from "./collabModel";
import { errorText, reportError, toError } from "./errors";
import { currentHubEpoch, expectReply, invoke, isHubEpoch } from "./rpc";
import { useMesh } from "./store";
import { cacheCollabPage } from "./timeline";

const MAX_COLLAB_TURN_EVENTS = 32;
let accessClock = 0;
const accessSeq = new Map<string, number>();

/** 刷新指定协作轮次缓存的最近访问序（不触发 Zustand 重渲染，供展开命中与视图按需保活）。 */
export function touchCollabTurnKey(key: string) {
  accessSeq.set(key, (accessClock += 1));
}

/** 按真 LRU 访问序写入协作轮次过程事件缓存，超出 32 键上限时优先淘汰访问序最小的非加载中条目。 */
function putCollabTurnEvents(
  prev: Record<string, CollabTurnEventsState>,
  key: string,
  value: CollabTurnEventsState,
): Record<string, CollabTurnEventsState> {
  touchCollabTurnKey(key);
  const next: Record<string, CollabTurnEventsState> = { ...prev, [key]: value };
  for (const k of accessSeq.keys()) {
    if (!(k in next)) accessSeq.delete(k);
  }
  const keys = Object.keys(next);
  const overflow = keys.length - MAX_COLLAB_TURN_EVENTS;
  if (overflow > 0) {
    const candidates = keys
      .filter((k) => k !== key && !next[k]?.loading)
      .sort((a, b) => (accessSeq.get(a) ?? 0) - (accessSeq.get(b) ?? 0));
    for (const dropKey of candidates.slice(0, overflow)) {
      delete next[dropKey];
      accessSeq.delete(dropKey);
    }
  }
  return next;
}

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
  const staleAppend = Boolean(
    !options.more && !options.force && existing && !existing.loaded && existing.events.length > 0,
  );
  const appendMode = Boolean(options.more || staleAppend);
  const afterSeq = options.more
    ? existing?.hasMore
      ? (existing.events.at(-1)?.seq ?? null)
      : null
    : staleAppend
      ? (existing?.events.at(-1)?.seq ?? null)
      : null;
  if (options.more ? afterSeq === null : !options.force && existing?.loaded) {
    if (existing) touchCollabTurnKey(key);
    return;
  }

  const reqId = nextCollabTurnReqId();
  useMesh.setState((s) => {
    const cur = s.collabTurnEvents[key];
    return {
      collabTurnEvents: putCollabTurnEvents(s.collabTurnEvents, key, {
        events: cur?.events ?? [],
        hasMore: cur?.hasMore ?? false,
        loading: true,
        loaded: cur?.loaded ?? false,
        error: null,
        reqId,
        stale: false,
      }),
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
      const previous = appendMode ? cur.events : EMPTY_TURN_EVENTS;
      const cursor = previous.at(-1)?.seq ?? -Infinity;
      // Hub 按序返回增量；仅在新页自身乱序时做局部排序。重复游标不重放，同时允许合法的 seq === 0。
      if (owned.some((e, i) => i > 0 && e.seq < owned[i - 1]!.seq))
        owned.sort((a, b) => a.seq - b.seq);
      const extra = owned.filter((e, i) => e.seq > cursor && e.seq !== owned[i - 1]?.seq);
      const events = extra.length ? previous.concat(extra) : previous;
      if (extra.length) cacheCollabPage(events, previous, extra);
      return {
        collabTurnEvents: putCollabTurnEvents(s.collabTurnEvents, key, {
          events,
          hasMore:
            options.more && cur.stale
              ? cur.hasMore || reply.has_more
              : reply.has_more && extra.length > 0,
          loading: false,
          loaded: !cur.stale,
          error: null,
          reqId,
          stale: cur.stale,
        }),
      };
    });
  } catch (err) {
    if (!isHubEpoch(epoch) || useMesh.getState().hubId !== hubId) return;
    const message = errorText(toError(err));
    const hasLoadedPages = Boolean(
      appendMode && useMesh.getState().collabTurnEvents[key]?.events.length,
    );
    if (hasLoadedPages) reportError(err);
    useMesh.setState((s) => {
      const cur = s.collabTurnEvents[key];
      if (cur?.reqId !== reqId) return s;
      if (appendMode && cur.events.length > 0) {
        // 加载更多或脏补齐失败时保留已加载页，但必须保留 error 与 stale 状态以便界面展示错误并提供重试入口。
        return {
          collabTurnEvents: {
            ...s.collabTurnEvents,
            [key]: { ...cur, loading: false, error: message, stale: cur.stale || staleAppend },
          },
        };
      }
      return {
        collabTurnEvents: {
          ...s.collabTurnEvents,
          [key]: { ...cur, loading: false, error: message },
        },
      };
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
