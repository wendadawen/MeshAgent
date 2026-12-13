// 左侧栏：Hub、新建会话、搜索、待处理、会话列表、已归档抽屉与设置入口。

import { useMemo, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, StatusDot } from "../../components/controls";
import { archive, openNewChat, selectSession } from "../../state/actions";
import { capabilities } from "../../state/connection";
import { useMesh } from "../../state/store";
import { openDialog, openSettings } from "../../state/ui";
import { SessionList } from "./SessionList";
import { SessionRow } from "./SessionRow";
import { HubMenu, InboxMenu } from "./SidebarMenus";
import styles from "./Sidebar.module.css";

export function Sidebar(props: { narrow: boolean; onCollapse: () => void }) {
  const [query, setQuery] = useState("");
  const [archOpen, setArchOpen] = useState(false);
  const sessions = useMesh((s) => s.sessions);
  const aliveCount = useMemo(() => sessions.filter((x) => x.process_alive).length, [sessions]);
  const { archived, legacy, kidsByParent } = useMemo(() => {
    const kids = new Map<string, number>();
    for (const s of sessions) {
      if (s.parent_id && s.archived) kids.set(s.parent_id, (kids.get(s.parent_id) ?? 0) + 1);
    }
    return {
      archived: sessions.filter((x) => x.archived && !x.parent_id),
      legacy: sessions.filter((x) => !x.archived && !x.parent_id && (kids.get(x.id) ?? 0) > 0),
      kidsByParent: kids,
    };
  }, [sessions]);
  const archivedTotal = archived.length + legacy.length;
  const activeId = useMesh((s) => (s.mode === "chat" ? s.activeId : null));
  const settingsOpen = useMesh((s) => s.mode === "settings");
  const online = useMesh((s) => s.connection.state === "connected");
  const hasLink = useMesh((s) => s.currentLink !== null);
  const canManageHost = online && hasLink;
  const canScan = capabilities().canScanQr;

  return (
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
        <button
          type="button"
          className={styles.newBtn}
          disabled={!online}
          onClick={() => openNewChat()}
        >
          <Icon name="compose" size={15} />
          新建会话
        </button>
        <label className={styles.search}>
          <Icon name="search" size={14} />
          <input
            value={query}
            placeholder="搜索会话"
            autoComplete="off"
            onChange={(e) => setQuery(e.target.value)}
          />
        </label>
        <InboxMenu />
      </div>

      <div className={styles.list}>
        <SessionList query={query} narrow={props.narrow} />
      </div>

      {archivedTotal > 0 && !query.trim() ? (
        <div className={styles.arch}>
          <button type="button" className={styles.archHead} onClick={() => setArchOpen((v) => !v)}>
            <Icon name={archOpen ? "chevD" : "chevR"} size={13} />
            已归档
            <span className={styles.archCount}>{archivedTotal}</span>
          </button>
          {archOpen ? (
            <>
              {archived.map((s) => {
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
                    onSelect={() => selectSession(s.id)}
                    onArchive={() => void archive(s.id, false)}
                  />
                );
              })}
              {legacy.map((s) => (
                <SessionRow
                  key={`legacy:${s.id}`}
                  session={s}
                  active={!props.narrow && s.id === activeId}
                  unread={false}
                  pinned={false}
                  runStartedAt={null}
                  note={`原主会话 · 含 ${kidsByParent.get(s.id) ?? 0} 条旧归档协作`}
                  onSelect={() => selectSession(s.id)}
                />
              ))}
            </>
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
            disabled={!canManageHost}
            title={
              canManageHost
                ? aliveCount > 0
                  ? `${aliveCount} 个后台进程常驻中，点击查看管理`
                  : "当前没有常驻后台进程，点击管理"
                : `${aliveCount} 个后台进程常驻中`
            }
            onClick={() => {
              if (canManageHost) openSettings("host");
            }}
          >
            <StatusDot tone={aliveCount > 0 ? "online" : "offline"} />
            <span>{aliveCount} 进程</span>
          </button>
        </div>
      )}
    </div>
  );
}
