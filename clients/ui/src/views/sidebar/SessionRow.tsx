// 侧栏会话行：外层纯布局容器，展开按钮、主选择按钮与右侧操作按钮彼此平行无嵌套。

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
      return "error";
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
  kid?: boolean;
  kids?: {
    running: number;
    total: number;
    idle: number;
    open: boolean;
    onToggle: () => void;
    onArchiveIdle: () => void;
  };
  onSelect: () => void;
  onPin: () => void;
  onArchive: () => void;
}) {
  const { session, kids } = props;
  const tone = toneOf(session, props.unread);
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
  ) : props.kid ? null : (
    <span className={styles.time} title={fullTime(session.updated_at)}>
      {relShort(session.updated_at, now)}
    </span>
  );
  const hasIdleKids = !props.kid && Boolean(kids && kids.idle > 0);
  const cls = [styles.row, props.kid ? styles.kid : "", props.active ? styles.rowOn : ""]
    .filter(Boolean)
    .join(" ");

  return (
    <div
      className={cls}
      title={session.title}
      data-menu-open={menuOpen ? "true" : undefined}
      data-has-idle-kids={hasIdleKids ? "true" : undefined}
    >
      {kids && kids.total > 0 ? (
        <button
          type="button"
          className={styles.caret}
          title={kids.open ? "收起子会话" : "展开子会话"}
          onClick={kids.onToggle}
        >
          <Icon name={kids.open ? "chevD" : "chevR"} size={12} />
        </button>
      ) : null}
      <button type="button" className={styles.rowMain} onClick={props.onSelect}>
        <StatusDot tone={tone} title={TONE_TITLE[tone]} />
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
      <span className={styles.acts}>
        {props.kid || session.archived ? null : (
          <IconButton
            size="row"
            active={props.pinned}
            className={props.pinned ? styles.pinOn : undefined}
            title={props.pinned ? "取消置顶" : "置顶"}
            onClick={props.onPin}
          >
            <Icon name="pin" size={14} />
          </IconButton>
        )}
        <IconButton size="row" title={session.archived ? "恢复" : "归档"} onClick={props.onArchive}>
          <Icon name={session.archived ? "restore" : "archive"} size={14} />
        </IconButton>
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
            {props.kid || session.archived ? null : (
              <MenuItem
                icon="pin"
                label={props.pinned ? "取消置顶" : "置顶"}
                onClick={() => {
                  setMenuOpen(false);
                  props.onPin();
                }}
              />
            )}
            {!props.kid && kids && kids.idle > 0 ? (
              <MenuItem
                icon="archive"
                label={`清理已完成子会话（${kids.idle}）`}
                onClick={() => {
                  setMenuOpen(false);
                  kids.onArchiveIdle();
                }}
              />
            ) : null}
            <MenuItem
              icon={session.archived ? "restore" : "archive"}
              label={session.archived ? "恢复" : "归档"}
              onClick={() => {
                setMenuOpen(false);
                props.onArchive();
              }}
            />
          </Popover>
        ) : null}
      </span>
    </div>
  );
}
