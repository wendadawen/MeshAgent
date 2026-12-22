// 左侧栏：Hub、新建会话、搜索、待处理、会话列表、已归档抽屉与设置入口。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, StatusDot } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { archive, openNewChat, selectSession } from "../../state/actions";
import { capabilities } from "../../state/connection";
import { isInteractive } from "../../state/reconnectGrace";
import { useMesh } from "../../state/store";
import { openDialog, openSettings } from "../../state/ui";
import { QuotaStrip } from "./QuotaStrip";
import { SessionList } from "./SessionList";
import { SessionRow, SidebarActiveCtx } from "./SessionRow";
import { HubMenu, InboxMenu } from "./SidebarMenus";
import { SidebarVirtualList } from "./SidebarVirtualList";
import styles from "./Sidebar.module.css";

export function Sidebar(props: { narrow: boolean; active?: boolean; onCollapse: () => void }) {
  const sideActive = props.active ?? true;
  const [query, setQuery] = useState("");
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
  const { aliveCount, archived, kidsByParent } = useMemo(() => {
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
    return {
      aliveCount: alive,
      archived: arch,
      kidsByParent: kids,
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

        <div className={styles.listWrap}>
          <div ref={listScrollRef} className={styles.list}>
            {props.narrow && !query.trim() ? <QuotaStrip narrow /> : null}
            <SessionList query={query} narrow={props.narrow} scrollRef={listScrollRef} />
            {props.narrow && archived.length > 0 && !query.trim() ? (
              <div className={styles.archInline}>
                <button
                  type="button"
                  className={styles.archHead}
                  onClick={() => setArchOpen((v) => !v)}
                >
                  <Icon name={archOpen ? "chevD" : "chevR"} size={14} />
                  已归档
                  <span className={styles.archCount}>{archived.length}</span>
                </button>
                {archOpen ? (
                  <div className={styles.archBody}>
                    {archived.map((s) => {
                      const count = kidsByParent.get(s.id) ?? 0;
                      return (
                        <SessionRow
                          key={s.id}
                          session={s}
                          narrow
                          active={false}
                          unread={false}
                          pinned={false}
                          runStartedAt={null}
                          note={count > 0 ? `含 ${count} 条归档协作` : undefined}
                          actionsDisabled={!online}
                          onSelect={handleSelect}
                          onArchive={handleRestore}
                        />
                      );
                    })}
                  </div>
                ) : null}
              </div>
            ) : null}
          </div>
        </div>

        {!props.narrow && archived.length > 0 && !query.trim() ? (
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
              <div className={styles.archBody}>
                <SidebarVirtualList
                  items={archived}
                  rowHeight={36}
                  scrollRef={archScrollRef}
                  renderItem={(s) => {
                    const count = kidsByParent.get(s.id) ?? 0;
                    return (
                      <SessionRow
                        key={s.id}
                        session={s}
                        narrow={false}
                        active={s.id === activeId}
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
              </div>
            ) : null}
          </div>
        ) : null}

        {props.narrow ? null : <QuotaStrip />}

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
