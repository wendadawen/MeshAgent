// 左侧栏会话条目、项目分组与状态点映射子组件。

import { Icon, VendorBadge } from "../components/Icon";
import { StatusDot, type StatusTone } from "../components/StatusDot";
import { folderName, formatShortTime } from "../state/prefs";
import type { MeshController, Session } from "../state/types";
import styles from "./SidebarView.module.css";

export interface ProjectGroup {
  key: string;
  label: string;
  cwd: string | null;
  sessions: Session[];
}

export function groupByProject(sessions: Session[]): ProjectGroup[] {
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

export function ProjectBlock(props: {
  group: ProjectGroup;
  closed: boolean;
  store: MeshController;
  settingsOpen: boolean;
  onToggle: () => void;
  onCreate: () => void;
  onSelect: (id: string) => void;
}) {
  const { group, store } = props;
  return (
    <div className={styles.group}>
      <div className={styles.groupRow} onClick={props.onToggle}>
        <Icon name={group.cwd ? "folder" : "inbox"} size={14} className={styles.groupIco} />
        <span className={styles.groupName} title={group.cwd ?? "无项目"}>
          {group.label}
        </span>
        <button
          type="button"
          className={styles.groupAdd}
          title={group.cwd ? `在 ${group.label} 新建会话` : "新建无项目会话"}
          onClick={(e) => {
            e.stopPropagation();
            props.onCreate();
          }}
        >
          <Icon name="plus" size={13} />
        </button>
      </div>
      {props.closed ? null : (
        <div className={styles.groupItems}>
          {group.sessions.map((s) => (
            <SessionRow
              key={s.id}
              session={s}
              active={!props.settingsOpen && s.id === store.activeId}
              unread={store.unreadIds.has(s.id)}
              pinned={store.pinnedIds.has(s.id)}
              onSelect={() => props.onSelect(s.id)}
              onPin={() => store.togglePin(s.id)}
              onArchive={() => void store.archive(true, s.id)}
            />
          ))}
        </div>
      )}
    </div>
  );
}

export function SessionRow(props: {
  session: Session;
  active: boolean;
  unread: boolean;
  pinned: boolean;
  onSelect: () => void;
  onPin: () => void;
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
        {!session.archived ? (
          <button
            type="button"
            className={props.pinned ? `${styles.rowActBtn} ${styles.pinOn}` : styles.rowActBtn}
            title={props.pinned ? "取消置顶" : "置顶"}
            onClick={(e) => {
              e.stopPropagation();
              props.onPin();
            }}
          >
            <Icon name="pin" size={13} />
          </button>
        ) : null}
        <button
          type="button"
          className={styles.rowActBtn}
          title={session.archived ? "恢复会话" : "归档会话"}
          onClick={(e) => {
            e.stopPropagation();
            props.onArchive();
          }}
        >
          <Icon name={session.archived ? "restore" : "archive"} size={13} />
        </button>
      </span>
    </div>
  );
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
