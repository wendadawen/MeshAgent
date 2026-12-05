// 左侧栏（1:1 对齐 docs/prototype/meshagent.html：Hub 下拉、置顶/项目/无项目分组、归档抽屉与拖动条）。

import { useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../components/Icon";
import { StatusDot, type StatusTone } from "../components/StatusDot";
import type { MeshController } from "../state/types";
import { ProjectBlock, SessionRow, groupByProject } from "./SidebarRows";
import styles from "./SidebarView.module.css";

export function SidebarView(props: {
  store: MeshController;
  settingsOpen: boolean;
  onCollapse: () => void;
  onStartDrag: (startX: number) => void;
  onResetWidth: () => void;
  onCreate: (presetCwd?: string | null) => void;
  onSelectSession: (sessionId: string) => void;
  onOpenSettings: () => void;
}) {
  const { store } = props;
  const [archivedOpen, setArchivedOpen] = useState(false);
  const [hubPop, setHubPop] = useState(false);
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});
  const topRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!hubPop) return;
    const onDown = (event: MouseEvent) => {
      if (topRef.current && !topRef.current.contains(event.target as Node)) setHubPop(false);
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [hubPop]);

  const pinned = useMemo(() => store.sessions.filter((s) => store.pinnedIds.has(s.id)), [store.sessions, store.pinnedIds]);
  const unpinned = useMemo(() => store.sessions.filter((s) => !store.pinnedIds.has(s.id)), [store.sessions, store.pinnedIds]);
  const groups = useMemo(() => groupByProject(unpinned), [unpinned]);
  const projectGroups = groups.filter((g) => g.cwd !== null);
  const looseGroup = groups.find((g) => g.cwd === null) ?? null;
  const pendingCount = useMemo(
    () => store.sessions.filter((s) => s.status === "waiting_approval").length,
    [store.sessions],
  );
  const hub = describeHub(store.connection, store.daemon.running);
  const searching = store.query.trim().length > 0;

  return (
    <aside className={styles.side}>
      <div className={styles.inner}>
        <div className={styles.top} ref={topRef}>
          <button
            type="button"
            className={hubPop ? `${styles.hubBtn} ${styles.hubOn}` : styles.hubBtn}
            title={hub.detail}
            onClick={() => setHubPop((v) => !v)}
          >
            <StatusDot tone={hub.tone} />
            <span className={styles.hubName}>{hub.label}</span>
            <Icon name="updown" size={13} className={styles.hubChev} />
          </button>
          <span className={styles.spacer} />
          <button type="button" className={styles.ib} title="收起侧栏 (⌘B)" onClick={props.onCollapse}>
            <Icon name="sidebar" size={15} />
          </button>

          {hubPop ? (
            <div className={styles.hubPop}>
              <div className={styles.popHead}>Hub</div>
              <div className={styles.popRow}>
                <Icon name="monitor" size={15} className={styles.groupIco} />
                <span className={styles.popTitle}>{hub.label}</span>
                <span className={styles.popMeta}>{hub.meta}</span>
                <Icon name="check" size={14} className={styles.accentIco} />
              </div>
              {store.capabilities.canManageLocalDaemon ? (
                <>
                  <div className={styles.popSep} />
                  <button
                    type="button"
                    className={styles.popBtn}
                    disabled={store.daemonBusy}
                    onClick={() => { setHubPop(false); void store.toggleDaemon(); }}
                  >
                    <Icon name="power" size={14} />
                    <span>{store.daemon.running ? "停止本机 Hub 服务" : "启动本机 Hub 服务"}</span>
                  </button>
                </>
              ) : null}
              <button
                type="button"
                className={styles.popBtn}
                onClick={() => { setHubPop(false); props.onOpenSettings(); }}
              >
                <Icon name="gear" size={14} />
                <span>Hub 设置与 Link 授权</span>
              </button>
            </div>
          ) : null}
        </div>

        <div className={styles.actions}>
          <button type="button" className={styles.newBtn} onClick={() => props.onCreate(null)}>
            <Icon name="compose" size={15} />
            <span>新建会话</span>
          </button>
          <label className={styles.search}>
            <Icon name="search" size={14} />
            <input value={store.query} placeholder="搜索会话" onChange={(event) => store.setQuery(event.target.value)} />
            {store.query ? (
              <button type="button" className={styles.clearSearch} aria-label="清空" onClick={() => store.setQuery("")}>
                <Icon name="x" size={12} />
              </button>
            ) : null}
          </label>
          {pendingCount > 0 ? (
            <button
              type="button"
              className={styles.inboxBtn}
              onClick={() => {
                const target = store.sessions.find((s) => s.status === "waiting_approval");
                if (target) props.onSelectSession(target.id);
              }}
            >
              <Icon name="inbox" size={15} className={styles.warnIco} />
              <span>待处理</span>
              <span className={styles.badge}>{pendingCount}</span>
            </button>
          ) : null}
        </div>

        <div className={styles.list}>
          {searching ? (
            <>
              <div className={styles.sec}>搜索结果</div>
              {store.sessions.length === 0 ? (
                <p className={styles.empty}>没有匹配的会话</p>
              ) : (
                store.sessions.map((s) => (
                  <SessionRow
                    key={s.id}
                    session={s}
                    active={!props.settingsOpen && s.id === store.activeId}
                    unread={store.unreadIds.has(s.id)}
                    pinned={store.pinnedIds.has(s.id)}
                    onSelect={() => props.onSelectSession(s.id)}
                    onPin={() => store.togglePin(s.id)}
                    onArchive={() => void store.archive(true, s.id)}
                  />
                ))
              )}
            </>
          ) : (
            <>
              {pinned.length > 0 ? (
                <>
                  <div className={styles.sec}>置顶</div>
                  {pinned.map((s) => (
                    <SessionRow
                      key={s.id}
                      session={s}
                      active={!props.settingsOpen && s.id === store.activeId}
                      unread={store.unreadIds.has(s.id)}
                      pinned
                      onSelect={() => props.onSelectSession(s.id)}
                      onPin={() => store.togglePin(s.id)}
                      onArchive={() => void store.archive(true, s.id)}
                    />
                  ))}
                </>
              ) : null}

              {projectGroups.length > 0 ? <div className={styles.sec}>项目</div> : null}
              {projectGroups.map((group) => (
                <ProjectBlock
                  key={group.key}
                  group={group}
                  closed={Boolean(collapsedGroups[group.key])}
                  store={store}
                  settingsOpen={props.settingsOpen}
                  onToggle={() => setCollapsedGroups((prev) => ({ ...prev, [group.key]: !prev[group.key] }))}
                  onCreate={() => props.onCreate(group.cwd)}
                  onSelect={props.onSelectSession}
                />
              ))}

              {looseGroup ? (
                <ProjectBlock
                  group={looseGroup}
                  closed={Boolean(collapsedGroups[looseGroup.key])}
                  store={store}
                  settingsOpen={props.settingsOpen}
                  onToggle={() => setCollapsedGroups((prev) => ({ ...prev, [looseGroup.key]: !prev[looseGroup.key] }))}
                  onCreate={() => props.onCreate(null)}
                  onSelect={props.onSelectSession}
                />
              ) : null}

              {pinned.length === 0 && projectGroups.length === 0 && !looseGroup ? (
                <p className={styles.empty}>暂无会话</p>
              ) : null}
            </>
          )}
        </div>

        {store.archivedSessions.length > 0 && !searching ? (
          <div className={styles.arch}>
            <button type="button" className={styles.archHead} onClick={() => setArchivedOpen((v) => !v)}>
              <Icon name={archivedOpen ? "chevD" : "chevR"} size={13} />
              <span>已归档</span>
              <span className={styles.archCount}>{store.archivedSessions.length}</span>
            </button>
            {archivedOpen ? (
              <div className={styles.archList}>
                {store.archivedSessions.map((s) => (
                  <SessionRow
                    key={s.id}
                    session={s}
                    active={!props.settingsOpen && s.id === store.activeId}
                    unread={false}
                    pinned={false}
                    onSelect={() => props.onSelectSession(s.id)}
                    onPin={() => store.togglePin(s.id)}
                    onArchive={() => void store.archive(false, s.id)}
                  />
                ))}
              </div>
            ) : null}
          </div>
        ) : null}

        <div className={styles.foot}>
          <button
            type="button"
            className={props.settingsOpen ? `${styles.footBtn} ${styles.footOn}` : styles.footBtn}
            onClick={props.onOpenSettings}
          >
            <Icon name="gear" size={16} />
            <span>设置</span>
          </button>
        </div>
      </div>

      <div
        className={styles.drag}
        title="拖动调整宽度，双击还原"
        onMouseDown={(event) => { if (event.button === 0) props.onStartDrag(event.clientX); }}
        onDoubleClick={props.onResetWidth}
      />
    </aside>
  );
}

function describeHub(
  connection: MeshController["connection"],
  daemonRunning: boolean,
): { tone: StatusTone; label: string; detail: string; meta: string } {
  switch (connection.state) {
    case "connected":
      return {
        tone: "online",
        label: connection.server.name,
        detail: `已连接 · ${connection.server.platform}`,
        meta: connection.latencyMs !== null ? `局域网 · ${connection.latencyMs}ms` : "本机直连",
      };
    case "connecting":
      return { tone: "running", label: "连接 Hub 中…", detail: "正在握手", meta: "连接中" };
    case "reconnecting":
      return { tone: "approval", label: `重连中 (${connection.attempt})`, detail: connection.lastError, meta: "重连中" };
    default:
      return {
        tone: "offline",
        label: daemonRunning ? "Hub 未连接" : "Hub 已停止",
        detail: "点击管理本机 Hub 服务",
        meta: "离线",
      };
  }
}
