// 侧栏会话行：仅展示顶层主会话，支持视觉退让分级、微角标与桌面悬停 150ms 预加载。

import { createContext, memo, useCallback, useContext, useEffect, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton, StatusDot, type DotTone } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { fullTime, relShort, tick, titleOf, VENDOR_NAME } from "../../state/format";
import { attentionOf, type SessionAttention } from "../../state/triage";
import type { Session } from "../../state/types";
import { useDismiss, useNow } from "../hooks";
import styles from "./SessionRow.module.css";

const HOVER_PREFETCH_MS = 150;

/** 移动端双行会话行固定高度，与 SessionRow.module.css 中窄屏 .row 高度保持单一真源对齐。 */
export const MOBILE_ROW_HEIGHT = 56;

const VENDOR_SHORT: Record<Session["provider"], string> = {
  agy: "Antigravity",
  codex: "Codex",
  claude: "Claude",
  mock: "Mock",
};

function canHoverPrefetch(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(hover: hover) and (pointer: fine)").matches
  );
}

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
  unread: "已完成 · 未读",
  waiting: "等待审批或回答",
  error: "执行失败",
};

const ATTENTION_CLASS: Record<SessionAttention, string | undefined> = {
  waiting: styles.attWaiting,
  error: styles.attError,
  unread: styles.attUnread,
  running: styles.attRunning,
  idle: styles.attIdle,
};

/** 侧栏可见性上下文：离屏或收起时冻结 RowTime 与 InboxPopover 定时器。 */
export const SidebarActiveCtx = createContext(true);

function RowTime(props: { running: boolean; runStartedAt: number | null; updatedAt: number }) {
  const active = useContext(SidebarActiveCtx);
  const now = useNow(active ? (props.running ? 1000 : 30_000) : null);
  return props.running ? (
    <span className={`${styles.time} ${styles.timeRun}`}>
      {tick(now - (props.runStartedAt ?? now))}
    </span>
  ) : (
    <span className={styles.time} title={fullTime(props.updatedAt)}>
      {relShort(props.updatedAt, now)}
    </span>
  );
}

export const SessionRow = memo(function SessionRow(props: {
  session: Session;
  narrow?: boolean;
  active: boolean;
  unread: boolean;
  pinned: boolean;
  runStartedAt: number | null;
  waitingCollab?: boolean;
  childCount?: number;
  busyChildCount?: number;
  note?: string;
  actionsDisabled?: boolean;
  onSelect: (sessionId: string) => void;
  onPin?: (sessionId: string) => void;
  onArchive?: (sessionId: string) => void;
  onPrefetch?: (sessionId: string) => void;
  onRowClickGuard?: (sessionId: string, detail: number) => boolean;
}) {
  const { session, onPrefetch } = props;
  const waitingCollab = Boolean(props.waitingCollab);
  const busyChildCount = props.busyChildCount ?? 0;
  const childCount = props.childCount ?? 0;
  const tone: DotTone = waitingCollab ? "waiting" : toneOf(session, props.unread);
  const attention: SessionAttention = attentionOf(
    { ...session, unread: props.unread },
    waitingCollab,
    busyChildCount > 0,
  );
  const toneTitle =
    waitingCollab && session.status !== "waiting_approval"
      ? "协作等待审批或回答"
      : TONE_TITLE[tone];
  const [menuOpen, setMenuOpen] = useState(false);
  const moreRef = useRef<HTMLSpanElement>(null);
  const prefetchTimerRef = useRef<number | null>(null);
  const closeMenu = useCallback(() => setMenuOpen(false), []);
  useDismiss(moreRef, menuOpen, closeMenu);

  const clearPrefetch = useCallback(() => {
    if (prefetchTimerRef.current !== null) {
      window.clearTimeout(prefetchTimerRef.current);
      prefetchTimerRef.current = null;
    }
  }, []);

  useEffect(() => clearPrefetch, [clearPrefetch]);

  const schedulePrefetch = useCallback(() => {
    if (!onPrefetch || session.archived || !canHoverPrefetch()) return;
    clearPrefetch();
    prefetchTimerRef.current = window.setTimeout(() => {
      prefetchTimerRef.current = null;
      onPrefetch(session.id);
    }, HOVER_PREFETCH_MS);
  }, [onPrefetch, session.archived, session.id, clearPrefetch]);

  const running = session.status === "running" && props.runStartedAt !== null;
  const canPin = !session.archived && Boolean(props.onPin);
  const canArchive = Boolean(props.onArchive);
  const hasActions = canPin || canArchive;
  const actsDisabled = Boolean(props.actionsDisabled);
  const cls = [
    styles.row,
    ATTENTION_CLASS[attention],
    props.note ? styles.rowSub : "",
    props.active ? styles.rowOn : "",
  ]
    .filter(Boolean)
    .join(" ");

  const childBadgeCls = waitingCollab
    ? `${styles.childBadge} ${styles.childBadgeWait}`
    : busyChildCount > 0
      ? `${styles.childBadge} ${styles.childBadgeBusy}`
      : styles.childBadge;
  const childBadgeTitle = waitingCollab
    ? `${childCount} 个协作 · 等待审批`
    : busyChildCount > 0
      ? `${childCount} 个协作 · ${busyChildCount} 进行中`
      : `${childCount} 个协作`;
  const stateHint = props.narrow
    ? waitingCollab && session.status !== "waiting_approval"
      ? { text: "协作待处理", cls: styles.stateWarn }
      : session.status === "waiting_approval"
        ? { text: "等待审批", cls: styles.stateWarn }
        : tone === "error"
          ? { text: "执行失败", cls: styles.stateErr }
          : session.status === "running"
            ? { text: "执行中", cls: styles.stateRun }
            : null
    : null;

  return (
    <div
      className={cls}
      title={session.title}
      data-session-id={session.id}
      data-attention={attention}
      data-menu-open={menuOpen ? "true" : undefined}
      onPointerEnter={schedulePrefetch}
      onPointerLeave={clearPrefetch}
    >
      <button
        type="button"
        className={styles.rowMain}
        onClick={(e) => {
          if (props.onRowClickGuard?.(session.id, e.detail)) {
            e.preventDefault();
            return;
          }
          props.onSelect(session.id);
        }}
      >
        <span className={styles.rowTop}>
          {tone !== "idle" ? <StatusDot tone={tone} title={toneTitle} /> : null}
          <span className={styles.titleBox}>
            <span className={styles.title}>{titleOf(session)}</span>
            {!props.narrow && props.note ? <span className={styles.note}>{props.note}</span> : null}
          </span>
          <span className={styles.timeSlot}>
            <RowTime
              running={running}
              runStartedAt={props.runStartedAt}
              updatedAt={session.updated_at}
            />
          </span>
        </span>
        <span className={styles.subMeta}>
          <span
            className={styles.vendorWrap}
            title={
              session.process_alive
                ? `${VENDOR_NAME[session.provider]} · 进程常驻`
                : VENDOR_NAME[session.provider]
            }
          >
            <VendorMark kind={session.provider} />
            {session.process_alive ? (
              <span className={styles.aliveBadge} aria-label="进程常驻" />
            ) : null}
          </span>
          {props.narrow ? (
            <span className={styles.vendorLabel}>{VENDOR_SHORT[session.provider]}</span>
          ) : null}
          {props.narrow && props.note ? <span className={styles.subNote}>{props.note}</span> : null}
          {childCount > 0 ? (
            <span className={childBadgeCls} title={childBadgeTitle} aria-label={childBadgeTitle}>
              <Icon name="branch" size={10} />
              <span>{childCount}</span>
            </span>
          ) : null}
          {stateHint ? (
            <span className={`${styles.stateHint} ${stateHint.cls}`}>{stateHint.text}</span>
          ) : null}
        </span>
      </button>
      {hasActions ? (
        <>
          <span className={styles.acts}>
            {canPin ? (
              <IconButton
                size="row"
                active={props.pinned}
                disabled={actsDisabled}
                className={props.pinned ? styles.pinOn : undefined}
                title={props.pinned ? "取消置顶" : "置顶"}
                onClick={() => props.onPin?.(session.id)}
              >
                <Icon name="pin" size={14} />
              </IconButton>
            ) : null}
            {canArchive ? (
              <IconButton
                size="row"
                disabled={actsDisabled}
                title={session.archived ? "恢复" : "归档"}
                onClick={() => props.onArchive?.(session.id)}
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
              <Popover
                placement="below-end"
                mobileSheet
                sheetTitle={titleOf(session)}
                onDismiss={closeMenu}
              >
                {canPin ? (
                  <MenuItem
                    icon="pin"
                    disabled={actsDisabled}
                    label={props.pinned ? "取消置顶" : "置顶"}
                    onClick={() => {
                      setMenuOpen(false);
                      props.onPin?.(session.id);
                    }}
                  />
                ) : null}
                {canArchive ? (
                  <MenuItem
                    icon={session.archived ? "restore" : "archive"}
                    disabled={actsDisabled}
                    label={session.archived ? "恢复" : "归档"}
                    onClick={() => {
                      setMenuOpen(false);
                      props.onArchive?.(session.id);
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
});
