// 协作子会话行与按轮只读回放行：将计时叶节点下沉、静态映射状态样式并隔离翻页加载与出错重试。

import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useAutoLoadOnScroll } from "../../components/asyncHooks";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton, Tag } from "../../components/controls";
import type { CollabChild, CollabTurn, CollabTurnStatus } from "../../protocol";
import {
  canInterruptChild,
  childState,
  collabTurnKey,
  EMPTY_TURN_EVENTS,
  type ChildState,
} from "../../state/collabModel";
import { loadCollabTurnEvents } from "../../state/collaboration";
import { refreshCollabIfDirty } from "../../state/collabRefresh";
import { compactDuration, modelLabel, titleOf } from "../../lib/format";
import { sessionById } from "../../state/sessionIndex";
import { useModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { foldEvents } from "../../state/timeline";
import type { Session } from "../../state/types";
import { useNow } from "../hooks";
import { ReadOnlyEntry } from "./CollabTurnBody";
import { anchorChatCollapse, releaseChatStick } from "./chatScrollInput";
import styles from "./Collaboration.module.css";

type BadgeTone = "active" | "muted" | "ok" | "error" | "warn";

const STATE_VIEW: Record<ChildState | CollabTurnStatus, [string, BadgeTone]> = {
  preparing: ["准备中", "active"],
  running: ["进行中", "active"],
  watching: ["后台任务", "muted"],
  waiting: ["待处理", "warn"],
  done: ["已完成", "ok"],
  error: ["出错", "error"],
  interrupted: ["已中断", "warn"],
};

const UNKNOWN_STATE_VIEW: [string, BadgeTone] = ["未知", "warn"];

function resolveStateView(status: string): [string, BadgeTone] {
  return Object.prototype.hasOwnProperty.call(STATE_VIEW, status)
    ? (STATE_VIEW[status as ChildState | CollabTurnStatus] ?? UNKNOWN_STATE_VIEW)
    : UNKNOWN_STATE_VIEW;
}

const BADGE_TONE_CLASS: Record<BadgeTone, string | undefined> = {
  active: styles.active,
  muted: styles.muted,
  ok: styles.ok,
  error: styles.error,
  warn: styles.warn,
};

/** 仅按子会话元数据兜底推算状态时，不因 turns 尚未拉取而误标成「准备中」。 */
export function resolveChildState(child: CollabChild, metadataOnly = false): ChildState {
  if (!metadataOnly) return childState(child);
  if (!child.archived && child.status === "waiting_approval") return "waiting";
  if (!child.archived && child.status === "running") return "running";
  if (!child.archived && (child.active_bg_tasks ?? 0) > 0) return "watching";
  if (child.status === "error") return "error";
  return "done";
}

function childPreview(child: CollabChild): { text: string; isError: boolean } | null {
  const lastTurn = child.turns.at(-1);
  const err = lastTurn?.error?.trim();
  if (err) return { text: err, isError: true };
  const summary = lastTurn?.summary?.trim();
  if (summary) return { text: summary, isError: false };
  return null;
}

/** 将 1s 计时器下沉至叶节点，避免协作列表父级和已完成行每秒重渲染。 */
const ChildElapsed = memo(function ChildElapsed(props: {
  child: CollabChild;
  state: ChildState;
  active: boolean;
}) {
  const { child, state, active } = props;
  const lastTurn = child.turns.at(-1);
  const isLive = state === "running" || state === "waiting" || state === "preparing";
  const now = useNow(active && isLive && lastTurn ? 1000 : null);
  if (!lastTurn) return null;
  let label: string | null = null;
  if (isLive) {
    label =
      Number.isFinite(lastTurn.created_at) && lastTurn.created_at > 0
        ? compactDuration(Math.max(0, now - lastTurn.created_at))
        : null;
  } else if (
    lastTurn.finished_at &&
    Number.isFinite(lastTurn.finished_at) &&
    Number.isFinite(lastTurn.created_at) &&
    lastTurn.finished_at >= lastTurn.created_at
  ) {
    label = compactDuration(lastTurn.finished_at - lastTurn.created_at);
  }
  return label ? <span className={styles.elapsed}>{label}</span> : null;
});

export const ParentFamilyRow = memo(function ParentFamilyRow(props: {
  session: Session;
  current: boolean;
  minimal?: boolean;
  onSelect: (sessionId: string) => void;
}) {
  const { session, current, minimal, onSelect } = props;
  const dotCls =
    session.status === "running"
      ? `${styles.railDot} ${styles.railDotActive}`
      : session.status === "waiting_approval"
        ? `${styles.railDot} ${styles.railDotWarn}`
        : session.status === "error"
          ? `${styles.railDot} ${styles.railDotErr}`
          : styles.railDot;
  const rowCls = current ? `${styles.childRowHead} ${styles.childRowCurrent}` : styles.childRowHead;
  const name = titleOf(session);
  return (
    <div
      className={minimal ? `${styles.parentWrap} ${styles.parentWrapMinimal}` : styles.parentWrap}
      data-collab-parent={session.id}
      data-current={current ? "true" : undefined}
    >
      <div className={rowCls}>
        <button
          type="button"
          className={minimal ? `${styles.childBtn} ${styles.childBtnMinimal}` : styles.childBtn}
          aria-current={current ? "page" : undefined}
          title={`切换到主会话：${name}`}
          onClick={() => onSelect(session.id)}
        >
          <span className={styles.childTop}>
            <span className={dotCls} aria-hidden="true" />
            <span className={minimal ? `${styles.name} ${styles.nameMinimal}` : styles.name}>
              {name}
            </span>
            {session.unread && !current ? (
              <span className={styles.unreadDot} aria-label="未读" title="未读" />
            ) : null}
            <span className={styles.parentTag}>主会话</span>
          </span>
        </button>
      </div>
    </div>
  );
});

export const ChildRow = memo(function ChildRow(props: {
  hubId: string | null;
  parent: Session;
  child: CollabChild;
  metadataOnly?: boolean;
  minimal?: boolean;
  current?: boolean;
  open: boolean;
  openTurns: Readonly<Record<string, boolean>>;
  connected: boolean;
  stopping: boolean;
  canOpen: boolean;
  pageActive: boolean;
  onToggleChild: (childId: string) => void;
  onToggleTurn: (childId: string, turnId: string) => void;
  onStopChild: (childId: string) => void;
  onOpenChild: (childId: string) => void;
}) {
  const { child, parent } = props;
  const itemRef = useRef<HTMLLIElement>(null);
  const models = useModels(child.provider);
  const unread = useMesh((s) => Boolean(sessionById(s.sessions, child.child_id)?.unread));
  const state = resolveChildState(child, props.metadataOnly);
  const [rawBadgeText, badgeTone] = resolveStateView(state);
  const badgeText =
    state === "watching" && (child.active_bg_tasks ?? 0) > 1
      ? `后台任务 ${child.active_bg_tasks}`
      : rawBadgeText;
  const modelText = modelLabel(models, child.model, null, false);
  const titleText = child.title || "未命名协作";
  const preview = childPreview(child);
  const canStop = canInterruptChild(parent, child);
  const isLive =
    !child.archived && (state === "running" || state === "waiting" || state === "preparing");
  const refreshedForExpandRef = useRef(false);

  // 展开仍在运行的子会话时若轮次为空、已标脏或含进行中轮次，主动补拉一次最新快照避免停在旧快照。
  useEffect(() => {
    if (!props.open) {
      refreshedForExpandRef.current = false;
      return;
    }
    if (refreshedForExpandRef.current || !props.connected || !props.pageActive || !isLive) return;
    refreshedForExpandRef.current = true;
    const hasRunningTurn = child.turns.some((t) => t.status === "running");
    const isStale =
      Boolean(useMesh.getState().collabDirty[parent.id]) ||
      child.turns.length === 0 ||
      hasRunningTurn;
    if (!isStale) return;
    if (!useMesh.getState().collabDirty[parent.id]) {
      useMesh.setState((s) =>
        s.collabDirty[parent.id] ? s : { collabDirty: { ...s.collabDirty, [parent.id]: true } },
      );
    }
    void refreshCollabIfDirty(parent.id);
  }, [props.open, props.connected, props.pageActive, isLive, parent.id, child.turns]);

  const minimal = Boolean(props.minimal);
  const current = Boolean(props.current);
  const canEnterChat = props.canOpen && !child.archived && !parent.archived;
  const showMinimalBadge =
    minimal && (state === "waiting" || state === "error" || state === "watching");
  const dotCls =
    state === "running" || state === "preparing"
      ? `${styles.railDot} ${styles.railDotActive}`
      : state === "waiting"
        ? `${styles.railDot} ${styles.railDotWarn}`
        : state === "error"
          ? `${styles.railDot} ${styles.railDotErr}`
          : state === "watching"
            ? `${styles.railDot} ${styles.railDotWatch}`
            : styles.railDot;
  const rowHeadCls = current
    ? `${styles.childRowHead} ${styles.childRowCurrent}`
    : styles.childRowHead;
  const hasRoundsToggle = canEnterChat && (child.turns.length > 0 || props.open);

  return (
    <li
      ref={itemRef}
      className={minimal ? `${styles.item} ${styles.itemMinimal}` : styles.item}
      data-collab-child={child.child_id}
      data-child-state={state}
      data-current={current ? "true" : undefined}
    >
      <div className={rowHeadCls}>
        <button
          type="button"
          className={minimal ? `${styles.childBtn} ${styles.childBtnMinimal}` : styles.childBtn}
          aria-current={current ? "page" : undefined}
          aria-expanded={!canEnterChat ? props.open : undefined}
          title={minimal ? `${titleText} · ${modelText} · ${badgeText}` : undefined}
          onClick={(e) => {
            if (canEnterChat) {
              props.onOpenChild(child.child_id);
              return;
            }
            if (props.open) anchorChatCollapse(e.currentTarget, itemRef.current);
            else releaseChatStick(e.currentTarget, itemRef.current);
            props.onToggleChild(child.child_id);
          }}
        >
          <span className={styles.childTop}>
            <span className={dotCls} aria-hidden="true" />
            {!minimal ? <VendorMark kind={child.provider} size="mark" /> : null}
            <span className={minimal ? `${styles.name} ${styles.nameMinimal}` : styles.name}>
              {titleText}
            </span>
            {unread ? <span className={styles.unreadDot} aria-label="未读" title="未读" /> : null}
            <ChildElapsed child={child} state={state} active={props.pageActive} />
            {!minimal || showMinimalBadge ? (
              <span className={`${styles.badge} ${BADGE_TONE_CLASS[badgeTone]}`}>{badgeText}</span>
            ) : null}
          </span>
          {!minimal || props.open ? (
            <span className={styles.childSub}>
              <span className={styles.model}>{modelText}</span>
              {child.turns.length > 0 ? (
                <span className={styles.roundsCount}>· {child.turns.length} 轮</span>
              ) : null}
              {child.archived ? <Tag>已归档</Tag> : null}
            </span>
          ) : null}
          {!minimal && preview ? (
            <span
              className={
                preview.isError
                  ? `${styles.childPreview} ${styles.childPreviewErr}`
                  : styles.childPreview
              }
              title={preview.text}
            >
              {preview.text}
            </span>
          ) : null}
        </button>
        {hasRoundsToggle || canStop ? (
          <div
            className={
              minimal && !props.open
                ? `${styles.childActions} ${styles.childActionsHover}`
                : styles.childActions
            }
          >
            {hasRoundsToggle ? (
              <IconButton
                size="sm"
                className={styles.childActionBtn}
                aria-label={props.open ? `收起 ${titleText} 轮次` : `展开 ${titleText} 轮次`}
                aria-expanded={props.open}
                title={props.open ? "收起分轮记录" : "展开分轮记录"}
                onClick={(e) => {
                  if (props.open) anchorChatCollapse(e.currentTarget, itemRef.current);
                  else releaseChatStick(e.currentTarget, itemRef.current);
                  props.onToggleChild(child.child_id);
                }}
              >
                <Icon name={props.open ? "chevD" : "chevR"} size={12} />
              </IconButton>
            ) : null}
            {canStop ? (
              <IconButton
                size="sm"
                className={styles.childStopBtn}
                disabled={!props.connected || props.stopping}
                aria-label={`停止 ${titleText}`}
                title="停止此协作项"
                onClick={() => props.onStopChild(child.child_id)}
              >
                <Icon name="stop" size={11} />
              </IconButton>
            ) : null}
          </div>
        ) : null}
      </div>

      {props.open ? (
        child.turns.length === 0 ? (
          <div className={styles.emptyNote}>暂无分轮记录</div>
        ) : (
          <ul className={styles.rounds} aria-label={`${child.title || "协作"}轮次列表`}>
            {child.turns.map((turn) => (
              <TurnRow
                key={turn.turn_id}
                hubId={props.hubId}
                parentId={parent.id}
                child={child}
                turn={turn}
                open={Boolean(props.openTurns[turn.turn_id])}
                connected={props.connected}
                snapshot={child.archived || parent.archived}
                onToggleTurn={props.onToggleTurn}
              />
            ))}
          </ul>
        )
      ) : null}
    </li>
  );
});

const TurnRow = memo(function TurnRow(props: {
  hubId: string | null;
  parentId: string;
  child: CollabChild;
  turn: CollabTurn;
  open: boolean;
  connected: boolean;
  snapshot: boolean;
  onToggleTurn: (childId: string, turnId: string) => void;
}) {
  const { hubId, parentId, child, turn } = props;
  const rowRef = useRef<HTMLLIElement>(null);
  const toggleRef = useRef<HTMLButtonElement>(null);
  const moreSentinelRef = useRef<HTMLButtonElement>(null);
  const awaitRevealRef = useRef(false);
  const key = hubId ? collabTurnKey(hubId, parentId, child.child_id, turn.turn_id) : null;
  const state = useMesh((s) => (key ? s.collabTurnEvents[key] : undefined));
  const [statusText, statusTone] = resolveStateView(turn.status);
  const preview = turn.summary?.trim() || turn.error?.trim() || "";

  // 取消 !state?.error 永锁：依赖展开/重连/失效边沿触发拉取；仅在真正 error（非重开/重连）或达有界上限时截停，
  // 对 error === null && !loaded 的 stream_lagged 恢复与 loading 期间标 stale 均正常补拉，切换 key 时重置全部 ref。
  const MAX_AUTO_REFRESH_RETRIES = 3;
  const prevKeyRef = useRef<string | null>(key);
  const prevTurnOpenRef = useRef(false);
  const prevConnectedRef = useRef(props.connected);
  const pendingForceRefreshRef = useRef(false);
  const autoRefreshCountRef = useRef(0);
  const [autoRetryExhausted, setAutoRetryExhausted] = useState(false);
  const isLoading = Boolean(state?.loading);
  const prevLoadingRef = useRef(isLoading);
  useEffect(() => {
    const keyChanged = prevKeyRef.current !== key;
    if (keyChanged) {
      prevKeyRef.current = key;
      prevTurnOpenRef.current = false;
      prevConnectedRef.current = props.connected;
      pendingForceRefreshRef.current = false;
      autoRefreshCountRef.current = 0;
      setAutoRetryExhausted(false);
      prevLoadingRef.current = isLoading;
    }
    const reconnected = !keyChanged && !prevConnectedRef.current && props.connected;
    prevConnectedRef.current = props.connected;
    const finishedLoading = !keyChanged && prevLoadingRef.current && !isLoading;
    prevLoadingRef.current = isLoading;
    if (!props.open) {
      prevTurnOpenRef.current = false;
      pendingForceRefreshRef.current = false;
      autoRefreshCountRef.current = 0;
      setAutoRetryExhausted(false);
      return;
    }
    if (reconnected) {
      autoRefreshCountRef.current = 0;
      setAutoRetryExhausted(false);
    }
    const justOpened = !prevTurnOpenRef.current;
    prevTurnOpenRef.current = true;
    if (turn.status !== "running") {
      pendingForceRefreshRef.current = false;
    } else if (justOpened) {
      pendingForceRefreshRef.current = true;
    }
    if (state?.loaded && !state?.stale && !state?.error) {
      autoRefreshCountRef.current = 0;
      setAutoRetryExhausted(false);
    }
    if (!props.connected || !hubId) return;
    const cur = key ? useMesh.getState().collabTurnEvents[key] : undefined;
    if (cur?.loading) return;
    if (!state?.loaded) {
      if (state?.error && !justOpened && !reconnected) {
        pendingForceRefreshRef.current = false;
        return;
      }
      if (finishedLoading && !justOpened) {
        if (autoRefreshCountRef.current >= MAX_AUTO_REFRESH_RETRIES) {
          pendingForceRefreshRef.current = false;
          setAutoRetryExhausted(true);
          return;
        }
        autoRefreshCountRef.current += 1;
      }
      pendingForceRefreshRef.current = false;
      void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id);
    } else if (pendingForceRefreshRef.current && turn.status === "running") {
      pendingForceRefreshRef.current = false;
      void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id, { force: true });
    } else if (state.stale && !state.error) {
      if (autoRefreshCountRef.current >= MAX_AUTO_REFRESH_RETRIES) return;
      autoRefreshCountRef.current += 1;
      pendingForceRefreshRef.current = false;
      void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id, { force: true });
    }
  }, [
    props.open,
    props.connected,
    hubId,
    key,
    parentId,
    child.child_id,
    turn.turn_id,
    turn.status,
    state?.loaded,
    state?.stale,
    state?.error,
    isLoading,
  ]);

  // 展开且仍在等待加载/回放落位时监听用户手动滚走；已 loaded 且非 loading 时不常驻 window 监听器。
  const trackReveal =
    props.open && (Boolean(state?.loading) || (props.connected && !state?.loaded));
  useEffect(() => {
    if (!props.open) {
      awaitRevealRef.current = false;
      return;
    }
    if (!trackReveal) return;
    const cancel = () => {
      awaitRevealRef.current = false;
    };
    window.addEventListener("wheel", cancel, { passive: true, capture: true });
    window.addEventListener("touchmove", cancel, { passive: true, capture: true });
    return () => {
      window.removeEventListener("wheel", cancel, true);
      window.removeEventListener("touchmove", cancel, true);
    };
  }, [props.open, trackReveal]);

  const events = state?.events ?? EMPTY_TURN_EVENTS;

  // 异步拉取完成并撑高后，若尚未手动滚走则再触发一次入屏露出。
  useEffect(() => {
    if (!props.open || !awaitRevealRef.current || state?.loading) return;
    if (!state?.loaded && events.length === 0) return;
    awaitRevealRef.current = false;
    releaseChatStick(toggleRef.current ?? rowRef.current, rowRef.current);
  }, [props.open, state?.loading, state?.loaded, events.length]);

  const folded = useMemo(() => (props.open ? foldEvents(events) : null), [props.open, events]);
  const hasEntries = Boolean(folded && folded.entries.length > 0);
  const retryMore = events.length > 0 && Boolean(state?.hasMore);
  const showSyncRetry =
    props.connected && !state?.loaded && !state?.loading && !state?.error && autoRetryExhausted;
  const triggerMore = useCallback(() => {
    void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id, { more: true });
  }, [parentId, child.child_id, turn.turn_id]);
  useAutoLoadOnScroll({
    enabled: Boolean(
      props.open && props.connected && state?.hasMore && !state.loading && !state.error,
    ),
    sentinelRef: moreSentinelRef,
    thresholdPx: 160,
    triggerKey: events.length,
    onLoadMore: triggerMore,
  });

  return (
    <li ref={rowRef} className={styles.turn}>
      <button
        ref={toggleRef}
        type="button"
        className={styles.turnToggle}
        aria-expanded={props.open}
        onClick={(e) => {
          if (props.open) {
            awaitRevealRef.current = false;
            anchorChatCollapse(e.currentTarget, rowRef.current);
          } else {
            awaitRevealRef.current = !state?.loaded;
            releaseChatStick(e.currentTarget, rowRef.current);
          }
          props.onToggleTurn(child.child_id, turn.turn_id);
        }}
      >
        <span className={styles.chev}>
          <Icon name={props.open ? "chevD" : "chevR"} size={11} />
        </span>
        <span className={styles.turnTitle}>第 {turn.round} 轮</span>
        <span className={`${styles.badge} ${BADGE_TONE_CLASS[statusTone]}`}>{statusText}</span>
        {preview ? <span className={styles.preview}>{preview}</span> : null}
      </button>

      {props.open ? (
        <div className={styles.body} data-collab-turn={turn.turn_id} data-readonly="true">
          {props.snapshot ? <div className={styles.note}>只读快照</div> : null}
          {hasEntries ? (
            folded!.entries.map((entry) => (
              <ReadOnlyEntry key={entry.key} parentId={parentId} entry={entry} />
            ))
          ) : state?.loading ? (
            <div className={styles.note}>加载中…</div>
          ) : !state?.error && !showSyncRetry ? (
            <div className={styles.note}>
              {preview || (state?.loaded ? "暂无明细" : "连接后查看")}
            </div>
          ) : null}
          {showSyncRetry || state?.error ? (
            <div className={styles.errRow}>
              <span className={styles.error}>
                {showSyncRetry ? "同步中断，请重试" : `加载失败：${state?.error}`}
              </span>
              <button
                type="button"
                className={styles.retryLink}
                disabled={Boolean(state?.error) && (!props.connected || state?.loading)}
                onClick={(e) => {
                  if (showSyncRetry) {
                    autoRefreshCountRef.current = 0;
                    setAutoRetryExhausted(false);
                  }
                  awaitRevealRef.current = true;
                  releaseChatStick(e.currentTarget, rowRef.current);
                  void loadCollabTurnEvents(
                    parentId,
                    child.child_id,
                    turn.turn_id,
                    !showSyncRetry && retryMore ? { more: true } : { force: true },
                  );
                }}
              >
                重试
              </button>
            </div>
          ) : null}
          {state?.hasMore && !state.error ? (
            <button
              ref={moreSentinelRef}
              type="button"
              className={styles.moreLink}
              disabled={!props.connected || state.loading}
              onClick={(e) => {
                awaitRevealRef.current = true;
                releaseChatStick(e.currentTarget, rowRef.current);
                triggerMore();
              }}
            >
              {state.loading ? "加载中…" : "加载更多过程"}
            </button>
          ) : null}
        </div>
      ) : null}
    </li>
  );
});
