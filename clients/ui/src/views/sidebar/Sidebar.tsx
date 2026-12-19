// 左侧栏：Hub、新建会话、搜索、待处理、会话列表、已归档抽屉与设置入口。

import { useCallback, useEffect, useMemo, useRef, useState, type RefObject } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, Segmented, StatusDot } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { archive, openNewChat, selectSession } from "../../state/actions";
import { capabilities } from "../../state/connection";
import { usePrefs } from "../../state/prefs";
import { isInteractive } from "../../state/reconnectGrace";
import { sessionGroups } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { openDialog, openSettings } from "../../state/ui";
import { isActiveTopSession, SessionList, type SessionViewFilter } from "./SessionList";
import { SessionRow, SidebarActiveCtx } from "./SessionRow";
import { HubMenu, InboxMenu } from "./SidebarMenus";
import { SidebarVirtualList } from "./SidebarVirtualList";
import styles from "./Sidebar.module.css";

export function Sidebar(props: { narrow: boolean; active?: boolean; onCollapse: () => void }) {
  const sideActive = props.active ?? true;
  const [query, setQuery] = useState("");
  const viewFilter = usePrefs((s) => s.sidebarFilter);
  const setViewFilter = useCallback((next: SessionViewFilter) => {
    usePrefs.getState().set({ sidebarFilter: next });
  }, []);
  const [archOpen, setArchOpen] = useState(false);
  const listScrollRef = useRef<HTMLDivElement | null>(null);
  const archScrollRef = useRef<HTMLDivElement | null>(null);
  const ime = useCompositionGuard();
  const hubId = useMesh((s) => s.hubId);
  const sessions = useMesh((s) => s.sessions);

  useEffect(() => {
    setQuery("");
  }, [hubId]);

  const handleSelect = useCallback((sessionId: string) => {
    selectSession(sessionId);
  }, []);

  const handleRestore = useCallback((sessionId: string) => {
    void archive(sessionId, false);
  }, []);
  const { aliveCount, archived, kidsByParent, topCount, activeCount } = useMemo(() => {
    const { top, busyParents } = sessionGroups(sessions);
    const kids = new Map<string, number>();
    const arch: typeof sessions = [];
    let alive = 0;
    for (const s of sessions) {
      if (s.process_alive) alive += 1;
      if (s.archived) {
        if (s.parent_id) kids.set(s.parent_id, (kids.get(s.parent_id) ?? 0) + 1);
        else arch.push(s);
      }
    }
    let active = 0;
    for (const s of top) {
      if (isActiveTopSession(s, busyParents)) active += 1;
    }
    return {
      aliveCount: alive,
      archived: arch,
      kidsByParent: kids,
      topCount: top.length,
      activeCount: active,
    };
  }, [sessions]);
  const activeId = useMesh((s) => (s.mode === "chat" ? s.activeId : null));
  const settingsOpen = useMesh((s) => s.mode === "settings");
  const online = useMesh(isInteractive);
  const canScan = capabilities().canScanQr;

  return (
    <SidebarActiveCtx.Provider value={sideActive}>
      <div className={styles.side}>
        <div className={styles.top}>
          <HubMenu />
          <span className={styles.spacer} />
          {props.narrow ? (
            <>
              {canScan ? (
                <IconButton
                  title="扫码添加 Hub"
                  onClick={() => openDialog({ kind: "addHub", scan: true })}
                >
                  <Icon name="scan" size={16} />
                </IconButton>
              ) : null}
              <IconButton title="设置" onClick={() => openSettings()}>
                <Icon name="gear" size={16} />
              </IconButton>
            </>
          ) : (
            <IconButton title="收起侧栏" onClick={props.onCollapse}>
              <Icon name="sidebar" size={15} />
            </IconButton>
          )}
        </div>

        <div className={styles.actions}>
          {!props.narrow ? (
            <button
              type="button"
              className={styles.newBtn}
              disabled={!online}
              onClick={() => openNewChat()}
            >
              <Icon name="compose" size={14} />
              新建会话
            </button>
          ) : null}
          <label className={styles.search}>
            <Icon name="search" size={14} />
            <input
              value={query}
              placeholder="搜索会话"
              autoComplete="off"
              onChange={(e) => setQuery(e.target.value)}
              onCompositionStart={ime.onCompositionStart}
              onCompositionEnd={ime.onCompositionEnd}
              onKeyDown={(e) => {
                if (ime.shouldIgnoreKeyDown(e)) return;
                if (e.key === "Escape" && query) {
                  e.preventDefault();
                  e.stopPropagation();
                  setQuery("");
                }
              }}
            />
            {query ? (
              <IconButton size="row" title="清空搜索" onClick={() => setQuery("")}>
                <Icon name="x" size={13} />
              </IconButton>
            ) : null}
          </label>
          <InboxMenu />
        </div>

        {!query.trim() && topCount > 0 ? (
          <div className={styles.filterWrap}>
            <Segmented
              value={viewFilter}
              onChange={setViewFilter}
              options={[
                ["project", "项目"],
                ["active", activeCount > 0 ? `活跃 ${activeCount}` : "活跃"],
                ["recent", "最近"],
              ]}
            />
          </div>
        ) : null}

        <div className={styles.listWrap}>
          <div ref={listScrollRef} className={styles.list}>
            <SessionList
              query={query}
              filter={viewFilter}
              narrow={props.narrow}
              scrollRef={listScrollRef}
            />
          </div>
          {props.narrow ? (
            <SidebarFab
              scrollRef={listScrollRef}
              disabled={!online}
              onClick={() => openNewChat()}
            />
          ) : null}
        </div>

        {archived.length > 0 && !query.trim() ? (
          <div ref={archScrollRef} className={styles.arch}>
            <button
              type="button"
              className={styles.archHead}
              onClick={() => setArchOpen((v) => !v)}
            >
              <Icon name={archOpen ? "chevD" : "chevR"} size={13} />
              已归档
              <span className={styles.archCount}>{archived.length}</span>
            </button>
            {archOpen ? (
              <SidebarVirtualList
                items={archived}
                rowHeight={34}
                scrollRef={archScrollRef}
                renderItem={(s) => {
                  const count = kidsByParent.get(s.id) ?? 0;
                  return (
                    <SessionRow
                      key={s.id}
                      session={s}
                      active={!props.narrow && s.id === activeId}
                      unread={false}
                      pinned={false}
                      runStartedAt={null}
                      note={count > 0 ? `含 ${count} 条归档协作` : undefined}
                      actionsDisabled={!online}
                      onSelect={handleSelect}
                      onArchive={handleRestore}
                    />
                  );
                }}
              />
            ) : null}
          </div>
        ) : null}

        {props.narrow ? null : (
          <div className={styles.foot}>
            <button
              type="button"
              className={settingsOpen ? `${styles.footBtn} ${styles.footOn}` : styles.footBtn}
              onClick={() => openSettings()}
            >
              <Icon name="gear" size={16} />
              设置
            </button>
            <button
              type="button"
              className={styles.procBtn}
              disabled={!online}
              title={
                online
                  ? aliveCount > 0
                    ? `${aliveCount} 个后台进程，点击管理`
                    : "管理后台进程"
                  : `${aliveCount} 个后台进程`
              }
              onClick={() => {
                if (online) openSettings("host");
              }}
            >
              <StatusDot tone={aliveCount > 0 ? "online" : "offline"} />
              <span>{aliveCount} 进程</span>
            </button>
          </div>
        )}
      </div>
    </SidebarActiveCtx.Provider>
  );
}

const COMPACT_SCROLL_THRESHOLD = 16;
const DIRECTION_DELTA = 4;
const IDLE_EXPAND_MS = 650;

/** 移动端侧栏悬浮新建按钮：下滚缩圆为纯图标，回顶或停顿后恢复展开。 */
export function SidebarFab(props: {
  scrollRef: RefObject<HTMLDivElement | null>;
  disabled?: boolean;
  onClick: () => void;
}) {
  const { scrollRef } = props;
  const [compact, setCompact] = useState(false);
  const lastTopRef = useRef(0);
  const idleTimerRef = useRef<number | null>(null);

  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    lastTopRef.current = el.scrollTop;
    const clearIdle = () => {
      if (idleTimerRef.current !== null) {
        window.clearTimeout(idleTimerRef.current);
        idleTimerRef.current = null;
      }
    };
    const onScroll = () => {
      const top = el.scrollTop;
      const delta = top - lastTopRef.current;
      lastTopRef.current = top;
      clearIdle();
      if (top <= COMPACT_SCROLL_THRESHOLD) {
        setCompact(false);
        return;
      }
      if (delta > DIRECTION_DELTA) setCompact(true);
      else if (delta < -DIRECTION_DELTA) setCompact(false);
      idleTimerRef.current = window.setTimeout(() => {
        idleTimerRef.current = null;
        setCompact(false);
      }, IDLE_EXPAND_MS);
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      el.removeEventListener("scroll", onScroll);
      clearIdle();
    };
  }, [scrollRef]);

  return (
    <button
      type="button"
      className={compact ? `${styles.fab} ${styles.fabCompact}` : styles.fab}
      data-compact={compact ? "true" : undefined}
      disabled={props.disabled}
      aria-label="新建会话"
      title="新建会话"
      onClick={props.onClick}
    >
      <Icon name="compose" size={18} />
      <span className={styles.fabLabel}>新建</span>
    </button>
  );
}
