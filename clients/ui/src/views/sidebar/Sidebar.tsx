// 左侧栏：Hub、新建会话、搜索、待处理、会话列表、已归档抽屉与设置入口。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, StatusDot } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { archive, openNewChat, selectSession } from "../../state/actions";
import { capabilities } from "../../state/connection";
import { isInteractive } from "../../state/reconnectGrace";
import { sessionById } from "../../state/sessionIndex";
import { useMesh } from "../../state/store";
import { openDialog, openSettings } from "../../state/ui";
import { QuotaStrip } from "./QuotaStrip";
import { SessionList } from "./SessionList";
import { SessionRow, sessionRowHeight, SidebarActiveCtx } from "./SessionRow";
import { HubMenu, InboxMenu } from "./SidebarMenus";
import { SidebarVirtualList } from "./SidebarVirtualList";
import styles from "./Sidebar.module.css";

export function Sidebar(props: { narrow: boolean; active?: boolean; onCollapse: () => void }) {
  const sideActive = props.active ?? true;
  const [query, setQuery] = useState("");
  const [archOpen, setArchOpen] = useState(false);
  const listScrollRef = useRef<HTMLDivElement | null>(null);
  const prevQueryRef = useRef("");
  const ime = useCompositionGuard();
  const hubId = useMesh((s) => s.hubId);
  const sessions = useMesh((s) => s.sessions);

  const lastScrolledArchRef = useRef<string | null>(null);
  const lastAutoExpandedArchRef = useRef<string | null>(null);

  useEffect(() => {
    setQuery("");
    setArchOpen(false);
    lastScrolledArchRef.current = null;
    lastAutoExpandedArchRef.current = null;
  }, [hubId]);

  // 搜索词清空时重置滚动位置，避免列表停留在旧搜索滚出的底部偏移。
  useEffect(() => {
    const wasFiltering = prevQueryRef.current.trim().length > 0;
    const isFiltering = query.trim().length > 0;
    prevQueryRef.current = query;
    if (wasFiltering && !isFiltering && listScrollRef.current) {
      listScrollRef.current.scrollTop = 0;
    }
  }, [query]);

  const handleSelect = useCallback((sessionId: string) => {
    selectSession(sessionId);
  }, []);

  const handleRestore = useCallback((sessionId: string) => {
    if (useMesh.getState().connection.state !== "connected") return;
    void archive(sessionId, false);
  }, []);
  const { archived, kidsByParent, archTwoLine } = useMemo(() => {
    const kids = new Map<string, number>();
    const arch: typeof sessions = [];
    for (const s of sessions) {
      if (s.archived) {
        if (s.parent_id) kids.set(s.parent_id, (kids.get(s.parent_id) ?? 0) + 1);
        else arch.push(s);
      }
    }
    return {
      archived: arch,
      kidsByParent: kids,
      archTwoLine: arch.some((s) => (kids.get(s.id) ?? 0) > 0),
    };
  }, [sessions]);
  const activeId = useMesh((s) => (s.mode === "chat" ? s.activeId : null));
  const effectiveActiveId = useMemo(() => {
    if (!activeId) return null;
    return sessionById(sessions, activeId)?.parent_id ?? activeId;
  }, [activeId, sessions]);
  const activeArchivedIndex = useMemo(() => {
    if (!effectiveActiveId) return -1;
    return archived.findIndex((s) => s.id === effectiveActiveId);
  }, [archived, effectiveActiveId]);
  // 选中已归档会话（或其已归档子会话）时自动展开「已归档」抽屉（同一会话仅自动展开一次，手动折叠不回弹）。
  useEffect(() => {
    if (activeArchivedIndex < 0 || !effectiveActiveId) {
      lastAutoExpandedArchRef.current = null;
      return;
    }
    if (lastAutoExpandedArchRef.current !== effectiveActiveId) {
      lastAutoExpandedArchRef.current = effectiveActiveId;
      setArchOpen(true);
    }
  }, [activeArchivedIndex, effectiveActiveId]);

  // 「已归档」展开且激活项位于归档列表内时，滚动虚拟列表容器使其落入可视区。
  useEffect(() => {
    if (!archOpen || activeArchivedIndex < 0 || !effectiveActiveId || query.trim()) {
      if (activeArchivedIndex < 0) lastScrolledArchRef.current = null;
      return;
    }
    if (lastScrolledArchRef.current === effectiveActiveId) return;
    const scroller = listScrollRef.current;
    if (!scroller) return;
    const rowH = sessionRowHeight(props.narrow, archTwoLine);
    const raf = window.requestAnimationFrame(() => {
      const esc =
        typeof CSS !== "undefined" && typeof CSS.escape === "function"
          ? CSS.escape(effectiveActiveId)
          : effectiveActiveId.replace(/\\/g, "\\\\").replace(/"/g, '\\"');
      const existing = scroller.querySelector<HTMLElement>(`[data-session-id="${esc}"]`);
      if (existing) {
        existing.scrollIntoView?.({ block: "nearest" });
      } else {
        const archEl = scroller.querySelector<HTMLElement>("[data-arch-body]");
        if (archEl) {
          const baseTop = archEl.offsetTop;
          const targetTop = Math.max(
            0,
            baseTop + activeArchivedIndex * rowH - scroller.clientHeight / 2,
          );
          scroller.scrollTop = targetTop;
        }
      }
      lastScrolledArchRef.current = effectiveActiveId;
    });
    return () => window.cancelAnimationFrame(raf);
  }, [archOpen, activeArchivedIndex, effectiveActiveId, query, props.narrow, archTwoLine]);
  const online = useMesh(isInteractive);
  const connected = useMesh((s) => s.connection.state === "connected");
  const canScan = capabilities().canScanQr;

  return (
    <SidebarActiveCtx.Provider value={sideActive}>
      <div className={styles.side}>
        <div className={styles.top}>
          <HubMenu />
          <span className={styles.spacer} />
          {props.narrow ? (
            <>
              <IconButton
                disabled={!online}
                title="新建会话"
                aria-label="新建会话"
                onClick={() => openNewChat()}
              >
                <Icon name="compose" size={16} />
              </IconButton>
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
                if (ime.shouldIgnoreKeyDown(e)) {
                  if (e.key === "Escape") {
                    e.preventDefault();
                    e.stopPropagation();
                  }
                  return;
                }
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

        <div className={styles.listWrap}>
          <div ref={listScrollRef} className={styles.list}>
            {props.narrow && !query.trim() ? <QuotaStrip narrow /> : null}
            <SessionList query={query} narrow={props.narrow} scrollRef={listScrollRef} />
            {archived.length > 0 && !query.trim() ? (
              <div className={styles.archInline}>
                <button
                  type="button"
                  aria-expanded={archOpen}
                  className={styles.archHead}
                  onClick={() => setArchOpen((v) => !v)}
                >
                  <Icon name={archOpen ? "chevD" : "chevR"} size={props.narrow ? 14 : 13} />
                  已归档
                  <span className={styles.archCount}>{archived.length}</span>
                </button>
                {archOpen ? (
                  <div className={styles.archBody} data-arch-body="">
                    <SidebarVirtualList
                      items={archived}
                      rowHeight={sessionRowHeight(props.narrow, archTwoLine)}
                      scrollRef={listScrollRef}
                      renderItem={(s) => {
                        const count = kidsByParent.get(s.id) ?? 0;
                        return (
                          <SessionRow
                            key={s.id}
                            session={s}
                            active={!props.narrow && s.id === effectiveActiveId}
                            unread={false}
                            pinned={false}
                            runStartedAt={null}
                            twoLine={archTwoLine}
                            note={count > 0 ? `含 ${count} 条归档协作` : undefined}
                            actionsDisabled={!connected}
                            onSelect={handleSelect}
                            onArchive={handleRestore}
                          />
                        );
                      }}
                    />
                  </div>
                ) : null}
              </div>
            ) : null}
          </div>
        </div>

        {props.narrow ? null : <QuotaStrip />}
        {props.narrow ? null : <SidebarFooter online={online} />}
      </div>
    </SidebarActiveCtx.Provider>
  );
}

function SidebarFooter(props: { online: boolean }) {
  const settingsOpen = useMesh((s) => s.mode === "settings");
  const aliveCount = useMesh((s) =>
    s.sessions.reduce((count, session) => count + (session.process_alive ? 1 : 0), 0),
  );
  return (
    <div className={styles.foot}>
      <button
        type="button"
        aria-current={settingsOpen ? "page" : undefined}
        className={settingsOpen ? `${styles.footBtn} ${styles.footOn}` : styles.footBtn}
        onClick={() => openSettings()}
      >
        <Icon name="gear" size={16} />
        设置
      </button>
      <button
        type="button"
        className={styles.procBtn}
        disabled={!props.online}
        title={
          props.online
            ? aliveCount > 0
              ? `${aliveCount} 个后台进程，点击管理`
              : "管理后台进程"
            : `${aliveCount} 个后台进程`
        }
        onClick={() => {
          if (props.online) openSettings("host");
        }}
      >
        <StatusDot tone={aliveCount > 0 ? "online" : "offline"} />
        <span>{aliveCount} 进程</span>
      </button>
    </div>
  );
}
