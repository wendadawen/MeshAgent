// 侧栏会话行：仅展示顶层主会话，支持视觉退让分级、微角标与桌面悬停 150ms 预加载。

import {
  createContext,
  memo,
  useCallback,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton, StatusDot, type DotTone } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { fullTime, relShort, tick, titleOf, VENDOR_NAME } from "../../lib/format";
import { attentionOf, type SessionAttention } from "../../state/triage";
import type { Session } from "../../state/types";
import { useDismiss, useNow } from "../hooks";
import { safeBidiText } from "../../lib/format";
import styles from "./SessionRow.module.css";

const HOVER_PREFETCH_MS = 150;
const ROW_ACTION_FOCUS_TTL_MS = 1_500;

/** 侧栏会话行固定盒高单一真源（与 SessionRow.module.css 1:1 严格对齐，零外边距折叠）。 */
export const DESKTOP_ROW_HEIGHT = 32;
export const MOBILE_ROW_HEIGHT = 48;
export const DESKTOP_SUB_ROW_HEIGHT = 48;
export const MOBILE_SUB_ROW_HEIGHT = 56;

export function sessionRowHeight(narrow: boolean, twoLine = false): number {
  if (twoLine) return narrow ? MOBILE_SUB_ROW_HEIGHT : DESKTOP_SUB_ROW_HEIGHT;
  return narrow ? MOBILE_ROW_HEIGHT : DESKTOP_ROW_HEIGHT;
}

function escapeSessionId(id: string): string {
  return typeof CSS !== "undefined" && typeof CSS.escape === "function"
    ? CSS.escape(id)
    : id.replace(/\\/g, "\\\\").replace(/"/g, '\\"');
}

interface PendingRowFocus {
  sessionId: string;
  scope: ParentNode;
  siblingIds: string[];
}

function capturePendingRowFocus(sessionId: string, anchor: Element | null): PendingRowFocus {
  const scope: ParentNode = anchor?.closest("aside") ?? document;
  const rows = Array.from(scope.querySelectorAll<HTMLElement>("[data-session-id]"));
  const idx = rows.findIndex((el) => el.dataset.sessionId === sessionId);
  const siblingIds: string[] = [];
  if (idx >= 0) {
    const nextId = rows[idx + 1]?.dataset.sessionId;
    const prevId = rows[idx - 1]?.dataset.sessionId;
    if (nextId && nextId !== sessionId) siblingIds.push(nextId);
    if (prevId && prevId !== sessionId) siblingIds.push(prevId);
  }
  return { sessionId, scope, siblingIds };
}

function focusAfterRowAction(pending: PendingRowFocus): void {
  if (!pending.scope.isConnected) return;
  if (document.querySelector('[role="dialog"][aria-modal="true"]')) return;
  const active = document.activeElement;
  if (active && active !== document.body && active !== document.documentElement) return;
  const findMain = (id: string) =>
    pending.scope.querySelector<HTMLElement>(
      `[data-session-id="${escapeSessionId(id)}"] [data-row-main]`,
    ) ??
    document.querySelector<HTMLElement>(
      `[data-session-id="${escapeSessionId(id)}"] [data-row-main]`,
    );
  const same = findMain(pending.sessionId);
  if (same) {
    same.focus({ preventScroll: true });
    return;
  }
  for (const sibId of pending.siblingIds) {
    const sib = findMain(sibId);
    if (sib) {
      sib.focus({ preventScroll: true });
      return;
    }
  }
  const searchInput =
    pending.scope.querySelector<HTMLElement>('input[type="search"], input[placeholder*="搜索"]') ??
    document.querySelector<HTMLElement>('input[type="search"], input[placeholder*="搜索"]');
  searchInput?.focus({ preventScroll: true });
}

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
  active: boolean;
  unread: boolean;
  pinned: boolean;
  runStartedAt: number | null;
  waitingCollab?: boolean;
  busyChildCount?: number;
  project?: string;
  note?: string;
  twoLine?: boolean;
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
  const baseTone: DotTone = toneOf(session, props.unread);
  const tone: DotTone = waitingCollab
    ? "waiting"
    : busyChildCount > 0 && baseTone === "idle"
      ? "running"
      : baseTone;
  const attention: SessionAttention = attentionOf(
    { ...session, unread: props.unread },
    waitingCollab,
    busyChildCount > 0,
  );
  const toneTitle =
    waitingCollab && session.status !== "waiting_approval"
      ? "协作等待审批或回答"
      : busyChildCount > 0 && baseTone === "idle"
        ? `协作进行中（${busyChildCount}）`
        : TONE_TITLE[tone];
  const [menuOpen, setMenuOpen] = useState(false);
  const rowRef = useRef<HTMLDivElement>(null);
  const moreRef = useRef<HTMLSpanElement>(null);
  const moreBtnRef = useRef<HTMLButtonElement | null>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const prevMenuOpenRef = useRef(false);
  const actsDisabled = Boolean(props.actionsDisabled);
  const pendingFocusRef = useRef<PendingRowFocus | null>(null);
  const lastActionFocusRef = useRef<PendingRowFocus | null>(null);
  const lastActionTimerRef = useRef<number | null>(null);
  const prevActsDisabledRef = useRef(actsDisabled);
  const menuId = useId();
  const prefetchTimerRef = useRef<number | null>(null);
  const closeMenu = useCallback(() => setMenuOpen(false), []);
  useDismiss(moreRef, menuOpen, closeMenu, popRef);

  const clearLastActionFocus = useCallback(() => {
    lastActionFocusRef.current = null;
    if (lastActionTimerRef.current !== null) {
      window.clearTimeout(lastActionTimerRef.current);
      lastActionTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    const wasDisabled = prevActsDisabledRef.current;
    prevActsDisabledRef.current = actsDisabled;
    if (wasDisabled && !actsDisabled) clearLastActionFocus();
  }, [actsDisabled, clearLastActionFocus]);

  useEffect(() => {
    const wasOpen = prevMenuOpenRef.current;
    prevMenuOpenRef.current = menuOpen;
    if (wasOpen && !menuOpen) {
      const pending = pendingFocusRef.current;
      if (pending) {
        pendingFocusRef.current = null;
        clearLastActionFocus();
        lastActionFocusRef.current = pending;
        lastActionTimerRef.current = window.setTimeout(
          clearLastActionFocus,
          ROW_ACTION_FOCUS_TTL_MS,
        );
        window.requestAnimationFrame(() => focusAfterRowAction(pending));
        return;
      }
      const active = document.activeElement;
      if (!active || active === document.body) {
        moreBtnRef.current?.focus({ preventScroll: true });
      }
    }
  }, [menuOpen, clearLastActionFocus]);

  // 置顶/归档同步或异步重排、卸载当前行时，将焦点迁移至新位置同会话、相邻行或搜索框。
  useLayoutEffect(
    () => () => {
      if (lastActionTimerRef.current !== null) {
        window.clearTimeout(lastActionTimerRef.current);
        lastActionTimerRef.current = null;
      }
      const pending = pendingFocusRef.current;
      if (pending) {
        pendingFocusRef.current = null;
        lastActionFocusRef.current = null;
        window.requestAnimationFrame(() => focusAfterRowAction(pending));
        return;
      }
      const last = lastActionFocusRef.current;
      if (last && rowRef.current?.contains(document.activeElement)) {
        lastActionFocusRef.current = null;
        window.requestAnimationFrame(() => focusAfterRowAction(last));
      }
    },
    [],
  );

  // Popover 初始聚焦外层容器，必须在容器本身监听方向键导航（V50-004 / S2-102）。
  useEffect(() => {
    if (!menuOpen) return;
    const pop = popRef.current;
    if (!pop) return;
    const onKeyDown = (e: globalThis.KeyboardEvent) => {
      if (e.key !== "ArrowDown" && e.key !== "ArrowUp" && e.key !== "Home" && e.key !== "End") {
        return;
      }
      const items = Array.from(
        pop.querySelectorAll<HTMLButtonElement>('[role="menuitem"]:not(:disabled)'),
      );
      if (items.length === 0) return;
      e.preventDefault();
      const idx = items.indexOf(document.activeElement as HTMLButtonElement);
      let nextIdx = 0;
      if (e.key === "ArrowDown") nextIdx = idx < 0 ? 0 : (idx + 1) % items.length;
      else if (e.key === "ArrowUp")
        nextIdx = idx < 0 ? items.length - 1 : (idx - 1 + items.length) % items.length;
      else if (e.key === "End") nextIdx = items.length - 1;
      items[nextIdx]?.focus({ preventScroll: true });
    };
    pop.addEventListener("keydown", onKeyDown);
    return () => pop.removeEventListener("keydown", onKeyDown);
  }, [menuOpen]);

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
  const hasSub = Boolean(props.project || props.note);
  const cls = [
    styles.row,
    ATTENTION_CLASS[attention],
    props.twoLine || hasSub ? styles.rowSub : "",
    props.active ? styles.rowOn : "",
  ]
    .filter(Boolean)
    .join(" ");

  const safeTitle = safeBidiText(titleOf(session));
  const safeProject = props.project ? safeBidiText(props.project) : undefined;
  const safeNote = props.note ? safeBidiText(props.note) : undefined;
  const safeCwd = session.cwd ? safeBidiText(session.cwd) : undefined;

  return (
    <div
      ref={rowRef}
      className={cls}
      title={safeBidiText(session.title)}
      data-session-id={session.id}
      data-attention={attention}
      data-menu-open={menuOpen ? "true" : undefined}
      onPointerEnter={schedulePrefetch}
      onPointerLeave={clearPrefetch}
      onBlur={(e) => {
        if (!(e.relatedTarget instanceof Node && e.currentTarget.contains(e.relatedTarget))) {
          clearLastActionFocus();
        }
      }}
    >
      <button
        type="button"
        className={styles.rowMain}
        data-row-main=""
        onClick={(e) => {
          if (props.onRowClickGuard?.(session.id, e.detail)) {
            e.preventDefault();
            return;
          }
          props.onSelect(session.id);
        }}
      >
        <span
          className={styles.statusSlot}
          data-status-slot=""
          aria-hidden={tone === "idle" ? "true" : undefined}
        >
          {tone !== "idle" ? <StatusDot tone={tone} title={toneTitle} /> : null}
        </span>
        <span className={styles.titleBox}>
          <span className={styles.title}>
            <bdi>{safeTitle}</bdi>
          </span>
          {hasSub ? (
            <span className={styles.sub}>
              {safeProject ? (
                <span
                  className={safeNote ? `${styles.proj} ${styles.projWithNote}` : styles.proj}
                  title={safeCwd}
                >
                  {session.cwd ? <Icon name="folder" size={11} className={styles.projIco} /> : null}
                  <span className={styles.projName}>
                    <bdi>{safeProject}</bdi>
                  </span>
                </span>
              ) : null}
              {safeProject && safeNote ? (
                <span className={styles.subSep} aria-hidden="true">
                  ·
                </span>
              ) : null}
              {safeNote ? (
                <span className={styles.note}>
                  <bdi>{safeNote}</bdi>
                </span>
              ) : null}
            </span>
          ) : null}
        </span>
        <span className={styles.vendorWrap} title={VENDOR_NAME[session.provider]}>
          <VendorMark kind={session.provider} />
        </span>
        <span className={styles.timeSlot}>
          <RowTime
            running={running}
            runStartedAt={props.runStartedAt}
            updatedAt={session.updated_at}
          />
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
          <span
            ref={(el) => {
              moreRef.current = el;
              moreBtnRef.current = el?.querySelector<HTMLButtonElement>("button") ?? null;
            }}
            className={styles.moreWrap}
          >
            <IconButton
              size="row"
              active={menuOpen}
              title="更多操作"
              aria-expanded={menuOpen}
              aria-haspopup="menu"
              aria-controls={menuOpen ? menuId : undefined}
              onClick={() => setMenuOpen((v) => !v)}
            >
              <Icon name="more" size={14} />
            </IconButton>
            {menuOpen ? (
              <Popover
                placement="below-end"
                mobileSheet
                sheetTitle={safeTitle}
                contentRef={popRef}
                onDismiss={closeMenu}
              >
                <div id={menuId} role="menu" aria-label="会话操作">
                  {canPin ? (
                    <MenuItem
                      icon="pin"
                      disabled={actsDisabled}
                      label={props.pinned ? "取消置顶" : "置顶"}
                      onClick={() => {
                        pendingFocusRef.current = capturePendingRowFocus(
                          session.id,
                          moreRef.current,
                        );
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
                        pendingFocusRef.current = capturePendingRowFocus(
                          session.id,
                          moreRef.current,
                        );
                        setMenuOpen(false);
                        props.onArchive?.(session.id);
                      }}
                    />
                  ) : null}
                </div>
              </Popover>
            ) : null}
          </span>
        </>
      ) : null}
    </div>
  );
});
