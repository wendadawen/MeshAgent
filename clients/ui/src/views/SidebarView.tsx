// 会话列表：新建、搜索、活跃与归档。

import { Button } from "../components/Button";
import { StatusDot, type StatusTone } from "../components/StatusDot";
import type { Session, SessionStatus } from "../state/types";
import styles from "./SidebarView.module.css";

export function SidebarView(props: {
  sessions: Session[];
  activeId: string | null;
  query: string;
  archived: boolean;
  onQuery: (query: string) => void;
  onArchived: (archived: boolean) => void;
  onCreate: () => void;
  onSelect: (sessionId: string) => void;
}) {
  return (
    <aside className={styles.side}>
      <div className={styles.tools}>
        <Button variant="primary" onClick={props.onCreate}>新会话</Button>
        <input
          className={styles.search}
          value={props.query}
          placeholder="搜索"
          onChange={(event) => props.onQuery(event.target.value)}
        />
        <div className={styles.tabs}>
          <button type="button" className={props.archived ? styles.tab : styles.tabOn} onClick={() => props.onArchived(false)}>活跃</button>
          <button type="button" className={props.archived ? styles.tabOn : styles.tab} onClick={() => props.onArchived(true)}>归档</button>
        </div>
      </div>
      <div className={styles.list}>
        {props.sessions.length === 0 ? <p className={styles.empty}>无会话</p> : null}
        {props.sessions.map((session) => (
          <button
            key={session.id}
            type="button"
            className={session.id === props.activeId ? styles.rowOn : styles.row}
            onClick={() => props.onSelect(session.id)}
          >
            <span className={styles.titleRow}>
              <StatusDot tone={toneOf(session.status)} />
              <span className={styles.title}>{session.title}</span>
            </span>
            <span className={styles.model}>{session.model}</span>
          </button>
        ))}
      </div>
    </aside>
  );
}

function toneOf(status: SessionStatus): StatusTone {
  if (status === "running") return "running";
  if (status === "waiting_approval") return "approval";
  if (status === "error") return "error";
  if (status === "archived") return "offline";
  return "online";
}
