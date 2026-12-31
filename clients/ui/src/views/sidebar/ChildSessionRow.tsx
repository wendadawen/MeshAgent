// 侧栏主会话下方轻量露出的活跃/当前子代理迷你行（仅状态展示与一键直达，不独立提供置顶或归档操作）。

import { memo, useCallback, useContext, useEffect, useRef } from "react";
import { Icon } from "../../components/Icon";
import { StatusDot, type DotTone } from "../../components/controls";
import type { CollabChild } from "../../protocol";
import { tick, titleOf } from "../../lib/format";
import type { Session } from "../../state/types";
import { useNow } from "../hooks";
import { safeBidiText } from "../../lib/format";
import { SidebarActiveCtx } from "./SessionRow";
import styles from "./SessionRow.module.css";

const HOVER_PREFETCH_MS = 150;

/** 侧栏子代理迷你行固定盒高单一真源（与 SessionRow.module.css 1:1 对齐，零外边距折叠）。 */
export const DESKTOP_CHILD_ROW_HEIGHT = 26;
export const MOBILE_CHILD_ROW_HEIGHT = 38;
export const SIDEBAR_CHILD_PREVIEW = 3;

export function childRowHeight(narrow: boolean): number {
  return narrow ? MOBILE_CHILD_ROW_HEIGHT : DESKTOP_CHILD_ROW_HEIGHT;
}

export interface SidebarChildItem {
  session: Session;
  bgTaskCount: number;
}

export type ChildListMode = "collapsed" | "preview" | "all";

/** 按折叠/预览/全展模式裁剪侧栏子代理列表（≥2 条时提供一键全部收起，预览态最多 3 条且保证当前子会话可见）。 */
export function sliceSidebarChildren(
  kids: readonly SidebarChildItem[],
  mode: ChildListMode,
  activeId: string | null,
): { shown: SidebarChildItem[]; hiddenCount: number; hasToggle: boolean } {
  if (kids.length <= 1) {
    return { shown: [...kids], hiddenCount: 0, hasToggle: false };
  }
  if (mode === "collapsed") {
    return { shown: [], hiddenCount: kids.length, hasToggle: true };
  }
  if (mode === "all" || kids.length <= SIDEBAR_CHILD_PREVIEW) {
    return { shown: [...kids], hiddenCount: 0, hasToggle: true };
  }
  const top = kids.slice(0, SIDEBAR_CHILD_PREVIEW);
  if (activeId && !top.some((item) => item.session.id === activeId)) {
    const activeItem = kids.find((item) => item.session.id === activeId);
    if (activeItem) {
      return {
        shown: [...kids.slice(0, SIDEBAR_CHILD_PREVIEW - 1), activeItem],
        hiddenCount: kids.length - SIDEBAR_CHILD_PREVIEW,
        hasToggle: true,
      };
    }
  }
  return {
    shown: top,
    hiddenCount: kids.length - top.length,
    hasToggle: true,
  };
}

function childPriority(session: Session, bgTaskCount: number): number {
  if (session.status === "waiting_approval") return 0;
  if (session.status === "running") return 1;
  if (bgTaskCount > 0) return 2;
  if (session.status === "error" || session.unread) return 3;
  return 4;
}

/** 仅筛出需要用户感知或正在查看的未归档子代理，已结清且已读的自动收敛不撑乱侧栏。 */
export function selectVisibleSidebarChildren(
  sessions: readonly Session[],
  collabs: Readonly<Record<string, readonly CollabChild[]>>,
  activeId: string | null,
): Map<string, SidebarChildItem[]> {
  const bgByChild = new Map<string, number>();
  for (const list of Object.values(collabs)) {
    for (const c of list) {
      if (!c.archived && (c.active_bg_tasks ?? 0) > 0) {
        bgByChild.set(c.child_id, c.active_bg_tasks ?? 0);
      }
    }
  }
  const byParent = new Map<string, SidebarChildItem[]>();
  for (const s of sessions) {
    if (s.archived || !s.parent_id) continue;
    const bgTaskCount = bgByChild.get(s.id) ?? 0;
    const shouldShow =
      s.id === activeId ||
      s.status === "waiting_approval" ||
      s.status === "running" ||
      s.unread ||
      bgTaskCount > 0;
    if (!shouldShow) continue;
    let list = byParent.get(s.parent_id);
    if (!list) {
      list = [];
      byParent.set(s.parent_id, list);
    }
    list.push({ session: s, bgTaskCount });
  }
  for (const list of byParent.values()) {
    list.sort(
      (a, b) =>
        childPriority(a.session, a.bgTaskCount) - childPriority(b.session, b.bgTaskCount) ||
        b.session.updated_at - a.session.updated_at,
    );
  }
  return byParent;
}

function ChildRunTime(props: { runStartedAt: number }) {
  const active = useContext(SidebarActiveCtx);
  const now = useNow(active ? 1000 : null);
  return (
    <span className={`${styles.childMeta} ${styles.childMetaRun}`}>
      {tick(now - props.runStartedAt)}
    </span>
  );
}

function canHoverPrefetch(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(hover: hover) and (pointer: fine)").matches
  );
}

export const ChildSessionRow = memo(function ChildSessionRow(props: {
  session: Session;
  bgTaskCount: number;
  active: boolean;
  runStartedAt: number | null;
  onSelect: (sessionId: string) => void;
  onPrefetch?: (sessionId: string) => void;
}) {
  const { session, bgTaskCount, active, runStartedAt, onSelect, onPrefetch } = props;
  const prefetchTimerRef = useRef<number | null>(null);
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

  const tone: DotTone | "watch" =
    session.status === "waiting_approval"
      ? "waiting"
      : session.status === "running"
        ? "running"
        : bgTaskCount > 0
          ? "watch"
          : session.status === "error" && session.unread
            ? "error"
            : session.unread
              ? "unread"
              : "idle";
  const safeTitle = safeBidiText(titleOf(session));
  const rowCls = [
    styles.childRow,
    active ? styles.childRowOn : "",
    tone === "waiting" ? styles.childRowWait : "",
    tone === "error" ? styles.childRowErr : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div
      className={rowCls}
      data-session-id={session.id}
      data-child-row="true"
      title={safeTitle}
      onPointerEnter={schedulePrefetch}
      onPointerLeave={clearPrefetch}
    >
      <button
        type="button"
        className={styles.childMain}
        aria-current={active ? "page" : undefined}
        onClick={() => onSelect(session.id)}
      >
        {tone === "watch" ? (
          <span className={styles.childWatchDot} aria-hidden="true" />
        ) : tone === "idle" ? (
          <span className={styles.childIdleDot} aria-hidden="true" />
        ) : (
          <StatusDot tone={tone} />
        )}
        <span className={styles.childTitle}>
          <bdi>{safeTitle}</bdi>
        </span>
        {session.status === "running" && runStartedAt !== null ? (
          <ChildRunTime runStartedAt={runStartedAt} />
        ) : session.status === "waiting_approval" ? (
          <span className={`${styles.childMeta} ${styles.childMetaWarn}`}>待审批</span>
        ) : bgTaskCount > 0 ? (
          <span className={styles.childMeta}>
            {bgTaskCount > 1 ? `后台 ${bgTaskCount}` : "后台任务"}
          </span>
        ) : session.status === "error" ? (
          <span className={`${styles.childMeta} ${styles.childMetaErr}`}>出错</span>
        ) : null}
      </button>
    </div>
  );
});

export const SidebarChildList = memo(function SidebarChildList(props: {
  items: readonly SidebarChildItem[];
  mode: ChildListMode;
  narrow: boolean;
  activeId: string | null;
  runStartedAt: Readonly<Record<string, number>>;
  onSelect: (sessionId: string) => void;
  onPrefetch?: (sessionId: string) => void;
  onModeChange: (next: ChildListMode) => void;
}) {
  const { items, mode, narrow, activeId, runStartedAt, onSelect, onPrefetch, onModeChange } = props;
  const { shown, hiddenCount, hasToggle } = sliceSidebarChildren(items, mode, activeId);
  const hasWaiting =
    mode === "collapsed" && items.some((i) => i.session.status === "waiting_approval");
  return (
    <>
      {shown.map((item) => (
        <ChildSessionRow
          key={item.session.id}
          session={item.session}
          bgTaskCount={item.bgTaskCount}
          active={!narrow && item.session.id === activeId}
          runStartedAt={runStartedAt[item.session.id] ?? null}
          onSelect={onSelect}
          onPrefetch={onPrefetch}
        />
      ))}
      {hasToggle ? (
        mode === "collapsed" ? (
          <button
            type="button"
            className={styles.childMore}
            data-child-more=""
            aria-expanded={false}
            onClick={() => onModeChange("preview")}
          >
            <Icon name="chevR" size={12} className={styles.childMoreIco} />
            <span>{items.length} 个子代理</span>
            {hasWaiting ? <span className={styles.childMetaWarn}>· 待审批</span> : null}
          </button>
        ) : (
          <div className={styles.childMoreBar} data-child-more="">
            {hiddenCount > 0 ? (
              <button
                type="button"
                className={styles.childMoreBtn}
                aria-expanded={false}
                onClick={() => onModeChange("all")}
              >
                更多 ({hiddenCount})
              </button>
            ) : null}
            <button
              type="button"
              className={styles.childMoreBtn}
              aria-expanded={true}
              onClick={() => onModeChange("collapsed")}
            >
              收起
            </button>
          </div>
        )
      ) : null}
    </>
  );
});
