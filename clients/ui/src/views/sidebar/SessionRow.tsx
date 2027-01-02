// 侧栏会话行：仅展示顶层主会话，支持视觉退让分级、微角标与桌面悬停 150ms 预加载。

import {
  createContext,
  memo,
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton, StatusDot, type DotTone } from "../../components/controls";
import { MenuItem } from "../../components/overlays";
import { fullTime, relCompact, safeBidiText, tick, titleOf, VENDOR_NAME } from "../../lib/format";
import { escapeCssIdent } from "../../lib/utils";
import { attentionOf, type SessionAttention } from "../../state/triage";
import { needsUser, type Session } from "../../state/types";
import { copyText } from "../../state/ui";
import { useNow } from "../hooks";
import { PressMenu, usePressMenu } from "../PressMenu";
import { RenameDialog } from "./RenameDialog";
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

const escapeSessionId = escapeCssIdent;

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
  if (needsUser(session)) return "waiting";
  switch (session.status) {
    case "running":
      return "running";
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

/** 侧栏可见性上下文：离屏或收起时冻结行尾计时与 InboxPopover 定时器。 */
export const SidebarActiveCtx = createContext(true);

/** 行尾一格：需要处理时写「待审批 / 出错」，其余显示运行计时或相对时间。 */
function RowTail(props: {
  attention: SessionAttention;
  answer: boolean;
  running: boolean;
  runStartedAt: number | null;
  updatedAt: number;
  bgTasks: number;
}) {
  const active = useContext(SidebarActiveCtx);
  const now = useNow(active ? (props.running ? 1000 : 30_000) : null);
  if (props.attention === "waiting") {
    return <span className={styles.timeWarn}>{props.answer ? "待回答" : "待审批"}</span>;
  }
  if (props.attention === "error") return <span className={styles.timeErr}>出错</span>;
  return props.running ? (
    <span className={`${styles.time} ${styles.timeRun}`}>
      {tick(now - (props.runStartedAt ?? now))}
    </span>
  ) : (
    <>
      {props.bgTasks > 0 ? <span className={styles.bg}>后台 {props.bgTasks}</span> : null}
      <span className={styles.time} title={fullTime(props.updatedAt)}>
        {relCompact(props.updatedAt, now)}
      </span>
    </>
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
  const { open: menuOpen, setOpen: setMenuOpen, bind: pressMenu } = usePressMenu();
  const [renaming, setRenaming] = useState(false);
  const rowRef = useRef<HTMLDivElement>(null);
  const mainRef = useRef<HTMLButtonElement>(null);
  const prevMenuOpenRef = useRef(false);
  const actsDisabled = Boolean(props.actionsDisabled);
  const pendingFocusRef = useRef<PendingRowFocus | null>(null);
  const lastActionFocusRef = useRef<PendingRowFocus | null>(null);
  const lastActionTimerRef = useRef<number | null>(null);
  const prevActsDisabledRef = useRef(actsDisabled);
  const prefetchTimerRef = useRef<number | null>(null);
  const closeMenu = useCallback(() => setMenuOpen(false), [setMenuOpen]);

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
        mainRef.current?.focus({ preventScroll: true });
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
    attention !== "idle" && attention !== "running" ? styles.rowStrong : "",
    props.twoLine ? styles.rowSub : "",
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
        ref={mainRef}
        type="button"
        className={styles.rowMain}
        data-row-main=""
        onClick={() => props.onSelect(session.id)}
        {...(hasActions ? pressMenu : {})}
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
          <RowTail
            attention={attention}
            answer={needsUser(session) && session.status !== "waiting_approval"}
            running={running}
            runStartedAt={props.runStartedAt}
            updatedAt={session.updated_at}
            bgTasks={session.status === "running" ? 0 : session.active_bg_tasks}
          />
        </span>
      </button>
      {hasActions ? (
        <>
          <span className={styles.acts} data-row-acts="">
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
          {menuOpen ? (
            <PressMenu title={safeTitle} label="会话操作" onClose={closeMenu}>
              {!session.archived ? (
                <MenuItem
                  icon="compose"
                  disabled={actsDisabled}
                  label="改名"
                  onClick={() => {
                    setMenuOpen(false);
                    setRenaming(true);
                  }}
                />
              ) : null}
              {canPin ? (
                <MenuItem
                  icon="pin"
                  disabled={actsDisabled}
                  label={props.pinned ? "取消置顶" : "置顶"}
                  onClick={() => {
                    pendingFocusRef.current = capturePendingRowFocus(session.id, rowRef.current);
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
                    pendingFocusRef.current = capturePendingRowFocus(session.id, rowRef.current);
                    setMenuOpen(false);
                    props.onArchive?.(session.id);
                  }}
                />
              ) : null}
              {session.cwd ? (
                <MenuItem
                  icon="copy"
                  label="复制路径"
                  onClick={() => {
                    setMenuOpen(false);
                    void copyText(session.cwd ?? "", "已复制路径");
                  }}
                />
              ) : null}
            </PressMenu>
          ) : null}
          {renaming ? <RenameDialog session={session} onClose={() => setRenaming(false)} /> : null}
        </>
      ) : null}
    </div>
  );
});
