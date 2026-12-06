// 侧栏会话行：状态点、标题、子会话计数、厂商小标、时间或运行计时；悬停换成置顶与归档。

import { Icon, VendorMark } from "../../components/Icon";
import { IconButton, StatusDot, type DotTone } from "../../components/controls";
import { fullTime, relShort, tick, titleOf, VENDOR_NAME } from "../../state/format";
import type { Session } from "../../state/types";
import { useNow } from "../hooks";
import styles from "./Sidebar.module.css";

export function toneOf(session: Session, unread: boolean): DotTone {
  switch (session.status) {
    case "running":
      return "running";
    case "waiting_approval":
      return "waiting";
    case "queued":
      return "queued";
    case "error":
      return "error";
    default:
      if (unread && !session.archived) return "unread";
      return session.process_alive ? "online" : "idle";
  }
}

export function SessionRow(props: {
  session: Session;
  active: boolean;
  unread: boolean;
  pinned: boolean;
  runStartedAt: number | null;
  kid?: boolean;
  kids?: { running: number; total: number; open: boolean; onToggle: () => void };
  onSelect: () => void;
  onPin: () => void;
  onArchive: () => void;
}) {
  const { session, kids } = props;
  const running = session.status === "running" && props.runStartedAt !== null;
  const now = useNow(running ? 1000 : 30_000);
  const time = running ? (
    <span className={`${styles.time} ${styles.timeRun}`}>
      {tick(now - (props.runStartedAt ?? now))}
    </span>
  ) : props.kid ? null : (
    <span className={styles.time} title={fullTime(session.updated_at)}>
      {relShort(session.updated_at, now)}
    </span>
  );
  const cls = [styles.row, props.kid ? styles.kid : "", props.active ? styles.rowOn : ""]
    .filter(Boolean)
    .join(" ");

  return (
    <div
      role="button"
      tabIndex={0}
      className={cls}
      title={session.title}
      onClick={props.onSelect}
      onKeyDown={(e) => {
        if (e.key === "Enter") props.onSelect();
      }}
    >
      {kids && kids.total > 0 ? (
        <button
          type="button"
          className={styles.caret}
          title={kids.open ? "收起子会话" : "展开子会话"}
          onClick={(e) => {
            e.stopPropagation();
            kids.onToggle();
          }}
        >
          <Icon name={kids.open ? "chevD" : "chevR"} size={12} />
        </button>
      ) : null}
      <StatusDot tone={toneOf(session, props.unread)} />
      <span className={styles.title}>{titleOf(session)}</span>
      <span className={styles.meta}>
        {kids && kids.total > 0 ? (
          <span
            className={styles.count}
            title={`子会话：${kids.running} 个进行中 / 共 ${kids.total} 个`}
          >
            {kids.running ? `${kids.running}/` : ""}
            {kids.total}
          </span>
        ) : null}
        <VendorMark kind={session.provider} title={VENDOR_NAME[session.provider]} />
        {time}
      </span>
      {props.kid ? null : (
        <span className={styles.acts}>
          {session.archived ? null : (
            <IconButton
              size="row"
              active={props.pinned}
              className={props.pinned ? styles.pinOn : undefined}
              title={props.pinned ? "取消置顶" : "置顶"}
              onClick={(e) => {
                e.stopPropagation();
                props.onPin();
              }}
            >
              <Icon name="pin" size={14} />
            </IconButton>
          )}
          <IconButton
            size="row"
            title={session.archived ? "恢复" : "归档"}
            onClick={(e) => {
              e.stopPropagation();
              props.onArchive();
            }}
          >
            <Icon name={session.archived ? "restore" : "archive"} size={14} />
          </IconButton>
        </span>
      )}
    </div>
  );
}
