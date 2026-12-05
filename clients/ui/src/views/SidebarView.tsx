// 左侧栏：Hub 连接状态、新建会话、搜索、按项目分组（含「无项目」）、折叠归档与设置入口。

import { useMemo, useState } from "react";
import { Icon, VendorBadge } from "../components/Icon";
import { StatusDot, type StatusTone } from "../components/StatusDot";
import { folderName, formatShortTime } from "../state/prefs";
import type { MeshController, Session } from "../state/types";
import styles from "./SidebarView.module.css";

interface ProjectGroup {
  key: string;
  label: string;
  cwd: string | null;
  sessions: Session[];
}

export function SidebarView(props: {
  store: MeshController;
  settingsOpen: boolean;
  onCollapse: () => void;
  onCreate: (presetCwd?: string | null) => void;
  onSelectSession: (sessionId: string) => void;
  onOpenSettings: () => void;
}) {
  const { store } = props;
  const [archivedOpen, setArchivedOpen] = useState(false);
  const [collapsedGroups, setCollapsedGroups] = useState<Record<string, boolean>>({});

  const groups = useMemo(() => groupByProject(store.sessions), [store.sessions]);
  const pendingCount = useMemo(
    () => store.sessions.filter((s) => s.status === "waiting_approval").length,
    [store.sessions],
  );
  const hub = describeHub(store.connection, store.daemon.running);

  return (
    <aside className={styles.side}>
      <div className={styles.inner}>
        <div className={styles.top}>
          <button type="button" className={styles.hubBtn} title={hub.detail} onClick={props.onOpenSettings}>
            <StatusDot tone={hub.tone} />
            <span className={styles.hubName}>{hub.label}</span>
          </button>
          <span className={styles.spacer} />
          {store.capabilities.canManageLocalDaemon ? (
            <button
              type="button"
              className={store.daemon.running ? `${styles.ib} ${styles.powerOn}` : styles.ib}
              title={store.daemonBusy ? "处理中…" : store.daemon.running ? "停止本机 Hub 服务" : "启动本机 Hub 服务"}
              disabled={store.daemonBusy}
              onClick={() => void store.toggleDaemon()}
            >
              <Icon name={store.daemonBusy ? "spin" : "power"} size={15} spin={store.daemonBusy} />
            </button>
          ) : null}
          <button type="button" className={styles.ib} title="收起侧栏" onClick={props.onCollapse}>
            <Icon name="sidebar" size={15} />
          </button>
        </div>

        <div className={styles.actions}>
          <button type="button" className={styles.newBtn} onClick={() => props.onCreate(null)}>
            <Icon name="compose" size={15} />
            <span>新建会话</span>
          </button>
          <label className={styles.search}>
            <Icon name="search" size={14} />
            <input
              value={store.query}
              placeholder="搜索会话"
              onChange={(event) => store.setQuery(event.target.value)}
            />
            {store.query ? (
              <button
                type="button"
                className={styles.clearSearch}
                aria-label="清空搜索"
                onClick={() => store.setQuery("")}
              >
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
          {groups.length === 0 ? (
            <p className={styles.empty}>{store.query ? "没有匹配的会话" : "还没有会话"}</p>
          ) : (
            groups.map((group) => {
              const closed = Boolean(collapsedGroups[group.key]);
              return (
                <div key={group.key} className={styles.group}>
                  <div
                    className={styles.groupRow}
                    onClick={() => setCollapsedGroups((prev) => ({ ...prev, [group.key]: !prev[group.key] }))}
                  >
                    <Icon name={group.cwd ? "folder" : "inbox"} size={14} className={styles.groupIco} />
                    <span className={styles.groupName} title={group.cwd ?? "无项目"}>
                      {group.label}
                    </span>
                    <button
                      type="button"
                      className={styles.groupAdd}
                      title={group.cwd ? `在 ${group.label} 新建会话` : "新建无项目会话"}
                      onClick={(event) => {
                        event.stopPropagation();
                        props.onCreate(group.cwd);
                      }}
                    >
                      <Icon name="plus" size={13} />
                    </button>
                  </div>
                  {closed ? null : (
                    <div className={styles.groupItems}>
                      {group.sessions.map((session) => (
                        <SessionRow
                          key={session.id}
                          session={session}
                          active={!props.settingsOpen && session.id === store.activeId}
                          unread={store.unreadIds.has(session.id)}
                          onSelect={() => props.onSelectSession(session.id)}
                          onArchive={() => void store.archive(true, session.id)}
                        />
                      ))}
                    </div>
                  )}
                </div>
              );
            })
          )}
        </div>

        {store.archivedSessions.length > 0 ? (
          <div className={styles.arch}>
            <button type="button" className={styles.archHead} onClick={() => setArchivedOpen((v) => !v)}>
              <Icon name={archivedOpen ? "chevD" : "chevR"} size={13} />
              <span>已归档</span>
              <span className={styles.archCount}>{store.archivedSessions.length}</span>
            </button>
            {archivedOpen ? (
              <div className={styles.archList}>
                {store.archivedSessions.map((session) => (
                  <SessionRow
                    key={session.id}
                    session={session}
                    active={!props.settingsOpen && session.id === store.activeId}
                    unread={false}
                    onSelect={() => props.onSelectSession(session.id)}
                    onArchive={() => void store.archive(false, session.id)}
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
            <Icon name="gear" size={15} />
            <span>设置</span>
          </button>
        </div>
      </div>
    </aside>
  );
}

function SessionRow(props: {
  session: Session;
  active: boolean;
  unread: boolean;
  onSelect: () => void;
  onArchive: () => void;
}) {
  const { session } = props;
  return (
    <div
      role="button"
      tabIndex={0}
      className={props.active ? `${styles.row} ${styles.rowOn}` : styles.row}
      onClick={props.onSelect}
      onKeyDown={(event) => {
        if (event.key === "Enter" || event.key === " ") props.onSelect();
      }}
    >
      <StatusDot tone={resolveTone(session, props.unread)} />
      <span className={styles.rowTitle}>{session.title}</span>
      <span className={styles.rowMeta}>
        <VendorBadge kind={session.provider} size="xs" />
        <span className={styles.rowTime}>{formatShortTime(session.updated_at)}</span>
      </span>
      <span className={styles.rowActs}>
        <button
          type="button"
          className={styles.rowActBtn}
          title={session.archived ? "恢复会话" : "归档会话"}
          onClick={(event) => {
            event.stopPropagation();
            props.onArchive();
          }}
        >
          <Icon name={session.archived ? "restore" : "archive"} size={13} />
        </button>
      </span>
    </div>
  );
}

function groupByProject(sessions: Session[]): ProjectGroup[] {
  const map = new Map<string, ProjectGroup>();
  for (const session of sessions) {
    const cwd = session.cwd && session.cwd.trim().length > 0 ? session.cwd : null;
    const key = cwd ?? "__none__";
    const existing = map.get(key);
    if (existing) existing.sessions.push(session);
    else map.set(key, { key, cwd, label: cwd ? folderName(cwd) : "无项目", sessions: [session] });
  }
  return [...map.values()].sort((a, b) => {
    if (a.cwd === null && b.cwd !== null) return 1;
    if (a.cwd !== null && b.cwd === null) return -1;
    return (b.sessions[0]?.updated_at ?? 0) - (a.sessions[0]?.updated_at ?? 0);
  });
}

function resolveTone(session: Session, unread: boolean): StatusTone {
  if (session.status === "running") return "running";
  if (session.status === "waiting_approval") return "approval";
  if (session.status === "queued") return "queued";
  if (session.status === "error") return "error";
  if (session.archived) return "offline";
  if (unread) return "unread";
  return "idle";
}

function describeHub(
  connection: MeshController["connection"],
  daemonRunning: boolean,
): { tone: StatusTone; label: string; detail: string } {
  switch (connection.state) {
    case "connected":
      return { tone: "online", label: connection.server.name, detail: `已连接 · ${connection.server.platform}` };
    case "connecting":
      return { tone: "running", label: "连接 Hub 中…", detail: "正在握手" };
    case "reconnecting":
      return { tone: "approval", label: `重连中 (${connection.attempt})`, detail: connection.lastError };
    default:
      return {
        tone: "offline",
        label: daemonRunning ? "Hub 未连接" : "Hub 已停止",
        detail: daemonRunning ? "点击查看设置" : "点击电源启动本机 Hub 服务",
      };
  }
}
