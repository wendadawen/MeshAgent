// 协作子会话行与按轮只读回放行：将计时叶节点下沉、静态映射状态样式并隔离翻页加载与出错重试。

import { memo, useEffect, useMemo, useRef } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import type { CollabChild, CollabTurn, CollabTurnStatus } from "../../protocol";
import {
  canInterruptChild,
  childState,
  collabTurnKey,
  EMPTY_TURN_EVENTS,
  type ChildState,
} from "../../state/collabModel";
import { loadCollabTurnEvents } from "../../state/collaboration";
import { compactDuration, modelLabel } from "../../lib/format";
import { sessionById } from "../../state/sessionIndex";
import { useModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { foldEvents } from "../../state/timeline";
import type { Session } from "../../state/types";
import { useNow } from "../hooks";
import { ReadOnlyEntry } from "./CollabTurnBody";
import { anchorChatCollapse, releaseChatStick } from "./chatScrollInput";
import styles from "./Collaboration.module.css";

type BadgeTone = "active" | "ok" | "error" | "warn";

const STATE_VIEW: Record<ChildState | CollabTurnStatus, [string, BadgeTone]> = {
  preparing: ["准备中", "active"],
  running: ["进行中", "active"],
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
  ok: styles.ok,
  error: styles.error,
  warn: styles.warn,
};

/** 仅按子会话元数据兜底推算状态时，不因 turns 尚未拉取而误标成「准备中」。 */
export function resolveChildState(child: CollabChild, metadataOnly = false): ChildState {
  if (!metadataOnly) return childState(child);
  if (!child.archived && child.status === "waiting_approval") return "waiting";
  if (!child.archived && child.status === "running") return "running";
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

export const ChildRow = memo(function ChildRow(props: {
  hubId: string | null;
  parent: Session;
  child: CollabChild;
  metadataOnly?: boolean;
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
  const [badgeText, badgeTone] = resolveStateView(state);
  const modelText = modelLabel(models, child.model, null, false);
  const titleText = child.title || "未命名协作";
  const preview = childPreview(child);
  const canStop = canInterruptChild(parent, child);

  return (
    <li
      ref={itemRef}
      className={styles.item}
      data-collab-child={child.child_id}
      data-child-state={state}
    >
      <div className={styles.childRowHead}>
        <button
          type="button"
          className={styles.childBtn}
          aria-expanded={props.open}
          onClick={(e) => {
            if (props.open) anchorChatCollapse(e.currentTarget, itemRef.current);
            else releaseChatStick(e.currentTarget, itemRef.current);
            props.onToggleChild(child.child_id);
          }}
        >
          <span className={styles.childTop}>
            <span className={styles.chev}>
              <Icon name={props.open ? "chevD" : "chevR"} size={12} />
            </span>
            <VendorMark kind={child.provider} size="mark" />
            <span className={styles.name}>{titleText}</span>
            {unread ? <span className={styles.unreadDot} aria-label="未读" title="未读" /> : null}
            <ChildElapsed child={child} state={state} active={props.pageActive} />
            <span className={`${styles.badge} ${BADGE_TONE_CLASS[badgeTone]}`}>{badgeText}</span>
          </span>
          <span className={styles.childSub}>
            <span className={styles.model}>{modelText}</span>
            {child.turns.length > 0 ? (
              <span className={styles.roundsCount}>· {child.turns.length} 轮</span>
            ) : null}
            {child.archived ? <Tag>已归档</Tag> : null}
          </span>
          {preview ? (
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
        {props.canOpen || canStop ? (
          <div className={styles.childActions}>
            {props.canOpen ? (
              <IconButton
                size="sm"
                className={styles.childActionBtn}
                aria-label="打开协作完整对话"
                title="打开协作完整对话"
                onClick={() => props.onOpenChild(child.child_id)}
              >
                <Icon name="external" size={12} />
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
  const awaitRevealRef = useRef(false);
  const key = hubId ? collabTurnKey(hubId, parentId, child.child_id, turn.turn_id) : null;
  const state = useMesh((s) => (key ? s.collabTurnEvents[key] : undefined));
  const [statusText, statusTone] = resolveStateView(turn.status);
  const preview = turn.summary?.trim() || turn.error?.trim() || "";

  // 取消 !state?.error 永锁：依赖展开/重连/失效边沿触发拉取，不依赖 error/loading 防止失败死循环。
  useEffect(() => {
    if (!props.open || !props.connected || !hubId || state?.loaded) return;
    const cur = key ? useMesh.getState().collabTurnEvents[key] : undefined;
    if (cur?.loading) return;
    void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id);
  }, [
    props.open,
    props.connected,
    hubId,
    key,
    parentId,
    child.child_id,
    turn.turn_id,
    state?.loaded,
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
          ) : !state?.error ? (
            <div className={styles.note}>
              {preview || (state?.loaded ? "暂无明细" : "连接后查看")}
            </div>
          ) : null}
          {state?.error ? (
            <div className={styles.errRow}>
              <span className={styles.error}>加载失败：{state.error}</span>
              <Button
                size="xs"
                disabled={!props.connected || state.loading}
                onClick={(e) => {
                  awaitRevealRef.current = true;
                  releaseChatStick(e.currentTarget, rowRef.current);
                  void loadCollabTurnEvents(
                    parentId,
                    child.child_id,
                    turn.turn_id,
                    retryMore ? { more: true } : { force: true },
                  );
                }}
              >
                重试
              </Button>
            </div>
          ) : null}
          {state?.hasMore && !state.error ? (
            <div>
              <Button
                size="xs"
                disabled={!props.connected || state.loading}
                onClick={(e) => {
                  awaitRevealRef.current = true;
                  releaseChatStick(e.currentTarget, rowRef.current);
                  void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id, { more: true });
                }}
              >
                {state.loading ? "加载中…" : "加载更多过程"}
              </Button>
            </div>
          ) : null}
        </div>
      ) : null}
    </li>
  );
});
