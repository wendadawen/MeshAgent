// 协作列表行：整行点击进入对话；首行标题与时间，次行模型名或出错原因（右侧栏只留出错与待处理原因），停止只在桌面悬停时出现。

import { memo } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import type { CollabChild } from "../../protocol";
import { canInterruptChild, childState, type ChildState } from "../../state/collabModel";
import { compactDuration, modelLabel, relCompact, titleOf } from "../../lib/format";
import { sessionById } from "../../state/sessionIndex";
import { useModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { useNow } from "../hooks";
import styles from "./Collaboration.module.css";

const DOT_CLASS: Partial<Record<ChildState, string | undefined>> = {
  preparing: styles.railDotActive,
  running: styles.railDotActive,
  waiting: styles.railDotWarn,
  error: styles.railDotErr,
  watching: styles.railDotWatch,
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

/** 将 1s 计时器下沉至叶节点，避免协作列表父级和已完成行每秒重渲染。 */
const ChildElapsed = memo(function ChildElapsed(props: {
  child: CollabChild;
  state: ChildState;
  active: boolean;
}) {
  const { child, state, active } = props;
  const lastTurn = child.turns.at(-1);
  const isLive = state === "running" || state === "waiting" || state === "preparing";
  const now = useNow(
    active && lastTurn ? (isLive ? 1000 : state === "done" ? 30_000 : null) : null,
  );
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
  const ago =
    state === "done" && lastTurn.finished_at ? `${relCompact(lastTurn.finished_at, now)} 前` : null;
  if (!label && !ago) return null;
  return (
    <span className={styles.elapsed}>
      {ago ? (
        <>
          {label ? <span className={styles.took}>{label} · </span> : null}
          {ago}
        </>
      ) : (
        label
      )}
    </span>
  );
});

export const ParentFamilyRow = memo(function ParentFamilyRow(props: {
  session: Session;
  kids: readonly CollabChild[];
  metadataOnly: boolean;
  current: boolean;
  minimal?: boolean;
  onSelect: (sessionId: string) => void;
}) {
  const { session, current, minimal, onSelect } = props;
  const states = props.kids.map((child) => resolveChildState(child, props.metadataOnly));
  const count = (...wanted: ChildState[]) => states.filter((s) => wanted.includes(s)).length;
  const waiting = count("waiting");
  const running = count("running", "preparing");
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
            {states.length > 0 ? (
              <span className={styles.parentStats}>
                {waiting > 0 ? (
                  <>
                    <span className={styles.warn}>{waiting} 待处理</span>
                    {" · "}
                  </>
                ) : null}
                {running > 0 ? `${running} 运行中 · ` : null}
                完成 {count("done")}/{states.length}
              </span>
            ) : null}
          </span>
        </button>
      </div>
    </div>
  );
});

export const ChildRow = memo(function ChildRow(props: {
  parent: Session;
  child: CollabChild;
  metadataOnly?: boolean;
  minimal?: boolean;
  current?: boolean;
  connected: boolean;
  stopping: boolean;
  canOpen: boolean;
  pageActive: boolean;
  onStopChild: (childId: string) => void;
  onOpenChild: (childId: string) => void;
}) {
  const { child, parent, minimal, current } = props;
  const models = useModels(child.provider);
  const unread = useMesh((s) => Boolean(sessionById(s.sessions, child.child_id)?.unread));
  const pending = useMesh((s) => sessionById(s.sessions, child.child_id)?.pending_summary);
  const state = resolveChildState(child, props.metadataOnly);
  const title = child.title || "未命名协作";
  const error = state === "error" ? child.turns.at(-1)?.error?.trim() : undefined;
  const bgTasks = child.active_bg_tasks ?? 0;
  const sub = [
    modelLabel(models, child.model, null, false),
    state === "interrupted" ? "已中断" : "",
    bgTasks > 0 ? `后台任务 ${bgTasks}` : "",
    child.archived ? "已归档" : "",
  ]
    .filter(Boolean)
    .join(" · ");
  const dotCls = DOT_CLASS[state] ? `${styles.railDot} ${DOT_CLASS[state]}` : styles.railDot;
  const reason = error ?? (state === "waiting" ? pending : undefined);
  const subLine = minimal ? reason : (error ?? sub);

  return (
    <li
      className={styles.item}
      data-collab-child={child.child_id}
      data-child-state={state}
      data-current={current ? "true" : undefined}
    >
      <div
        className={
          current ? `${styles.childRowHead} ${styles.childRowCurrent}` : styles.childRowHead
        }
      >
        <button
          type="button"
          className={minimal ? `${styles.childBtn} ${styles.childBtnMinimal}` : styles.childBtn}
          aria-current={current ? "page" : undefined}
          title={reason ?? (minimal ? `${title} · ${sub}` : undefined)}
          disabled={!props.canOpen}
          onClick={() => props.onOpenChild(child.child_id)}
        >
          <span className={styles.childTop}>
            <span className={dotCls} aria-hidden="true" />
            <span className={minimal ? `${styles.name} ${styles.nameMinimal}` : styles.name}>
              {title}
            </span>
            {unread ? <span className={styles.unreadDot} aria-label="未读" title="未读" /> : null}
            {state === "waiting" ? (
              <span className={`${styles.badge} ${styles.warn}`}>待审批</span>
            ) : state === "error" ? (
              <span className={`${styles.badge} ${styles.error}`}>出错</span>
            ) : (
              <ChildElapsed child={child} state={state} active={props.pageActive} />
            )}
          </span>
          {subLine ? (
            <span className={error ? `${styles.childSub} ${styles.error}` : styles.childSub}>
              {subLine}
            </span>
          ) : null}
        </button>
        {canInterruptChild(parent, child) ? (
          <IconButton
            size="sm"
            className={styles.childStopBtn}
            disabled={!props.connected || props.stopping}
            aria-label={`停止 ${title}`}
            title="停止"
            onClick={() => props.onStopChild(child.child_id)}
          >
            <Icon name="stop" size={11} />
          </IconButton>
        ) : null}
      </div>
    </li>
  );
});
