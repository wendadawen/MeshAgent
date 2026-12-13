// 侧栏会话行：仅展示顶层主会话，主选择按钮与右侧操作按钮平行无嵌套。

import { useCallback, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton, StatusDot, type DotTone } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { fullTime, relShort, tick, titleOf, VENDOR_NAME } from "../../state/format";
import type { Session } from "../../state/types";
import { useDismiss, useNow } from "../hooks";
import styles from "./Sidebar.module.css";

/** 左侧状态点仅反映会话对话状态，不再混入后台热进程存活呼吸灯以免产生“仍在运行”的误解。 */
export function toneOf(session: Session, unread: boolean): DotTone {
  switch (session.status) {
    case "running":
      return "running";
    case "waiting_approval":
      return "waiting";
    case "error":
      return unread && !session.archived ? "error" : "idle";
    default:
      if (unread && !session.archived) return "unread";
      return "idle";
  }
}

const TONE_TITLE: Partial<Record<DotTone, string>> = {
  running: "执行中",
  unread: "已完成（未读）",
  waiting: "等待审批或回答",
  error: "执行失败",
};

export function SessionRow(props: {
  session: Session;
  active: boolean;
  unread: boolean;
  pinned: boolean;
  runStartedAt: number | null;
  waitingCollab?: boolean;
  note?: string;
  onSelect: () => void;
  onPin?: () => void;
  onArchive?: () => void;
}) {
  const { session } = props;
  const tone: DotTone = props.waitingCollab ? "waiting" : toneOf(session, props.unread);
  const toneTitle =
    props.waitingCollab && session.status !== "waiting_approval"
      ? "协作等待审批或回答"
      : TONE_TITLE[tone];
  const [menuOpen, setMenuOpen] = useState(false);
  const moreRef = useRef<HTMLSpanElement>(null);
  const closeMenu = useCallback(() => setMenuOpen(false), []);
  useDismiss(moreRef, menuOpen, closeMenu);
  const running = session.status === "running" && props.runStartedAt !== null;
  const now = useNow(running ? 1000 : 30_000);
  const time = running ? (
    <span className={`${styles.time} ${styles.timeRun}`}>
      {tick(now - (props.runStartedAt ?? now))}
    </span>
  ) : (
    <span className={styles.time} title={fullTime(session.updated_at)}>
      {relShort(session.updated_at, now)}
    </span>
  );
  const canPin = !session.archived && Boolean(props.onPin);
  const canArchive = Boolean(props.onArchive);
  const hasActions = canPin || canArchive;
  const cls = [styles.row, props.note ? styles.rowSub : "", props.active ? styles.rowOn : ""]
    .filter(Boolean)
    .join(" ");

  return (
    <div className={cls} title={session.title} data-menu-open={menuOpen ? "true" : undefined}>
      <button type="button" className={styles.rowMain} onClick={props.onSelect}>
        <StatusDot tone={tone} title={toneTitle} />
        <span className={styles.titleBox}>
          <span className={styles.title}>{titleOf(session)}</span>
          {props.note ? <span className={styles.note}>{props.note}</span> : null}
        </span>
        <span className={styles.meta}>
          <span
            className={styles.vendorWrap}
            title={
              session.process_alive
                ? `${VENDOR_NAME[session.provider]}（后台进程常驻中）`
                : VENDOR_NAME[session.provider]
            }
          >
            <VendorMark kind={session.provider} />
            {session.process_alive ? (
              <span className={styles.aliveBadge} aria-label="后台进程常驻中" />
            ) : null}
          </span>
          {time}
        </span>
      </button>
      {hasActions ? (
        <>
          <span className={styles.acts}>
            {canPin ? (
              <IconButton
                size="row"
                active={props.pinned}
                className={props.pinned ? styles.pinOn : undefined}
                title={props.pinned ? "取消置顶" : "置顶"}
                onClick={props.onPin}
              >
                <Icon name="pin" size={14} />
              </IconButton>
            ) : null}
            {canArchive ? (
              <IconButton
                size="row"
                title={session.archived ? "恢复" : "归档"}
                onClick={props.onArchive}
              >
                <Icon name={session.archived ? "restore" : "archive"} size={14} />
              </IconButton>
            ) : null}
          </span>
          <span ref={moreRef} className={styles.moreWrap}>
            <IconButton
              size="row"
              active={menuOpen}
              title="更多操作"
              onClick={() => setMenuOpen((v) => !v)}
            >
              <Icon name="more" size={14} />
            </IconButton>
            {menuOpen ? (
              <Popover placement="below-end">
                {canPin ? (
                  <MenuItem
                    icon="pin"
                    label={props.pinned ? "取消置顶" : "置顶"}
                    onClick={() => {
                      setMenuOpen(false);
                      props.onPin?.();
                    }}
                  />
                ) : null}
                {canArchive ? (
                  <MenuItem
                    icon={session.archived ? "restore" : "archive"}
                    label={session.archived ? "恢复" : "归档"}
                    onClick={() => {
                      setMenuOpen(false);
                      props.onArchive?.();
                    }}
                  />
                ) : null}
              </Popover>
            ) : null}
          </span>
        </>
      ) : null}
    </div>
  );
}
