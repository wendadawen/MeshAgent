// 侧栏会话列表：置顶、按项目目录分组、无项目组；搜索时平铺显示结果。

import { useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton, StatusDot } from "../../components/controls";
import { archive, pin, selectSession } from "../../state/actions";
import { baseName, titleOf, VENDOR_NAME } from "../../state/format";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { openDialog } from "../../state/ui";
import { useConfirmAction } from "../hooks";
import { SessionRow } from "./SessionRow";
import styles from "./Sidebar.module.css";

const PREVIEW = 3;
const KID_PREVIEW = 2;

interface Group {
  key: string;
  name: string;
  dir: string | null;
  sessions: Session[];
}

function groupByDir(list: Session[]): Group[] {
  const map = new Map<string, Group>();
  for (const s of list) {
    const key = s.cwd ?? "";
    const g = map.get(key) ?? {
      key,
      name: s.cwd ? baseName(s.cwd) : "无项目",
      dir: s.cwd,
      sessions: [],
    };
    g.sessions.push(s);
    map.set(key, g);
  }
  const groups = [...map.values()];
  const named = groups.filter((g) => g.dir !== null);
  return [...named, ...groups.filter((g) => g.dir === null)];
}

export function SessionList(props: { query: string; narrow: boolean }) {
  const sessions = useMesh((s) => s.sessions);
  const activeId = useMesh((s) => (s.mode === "chat" ? s.activeId : null));
  const runStartedAt = useMesh((s) => s.runStartedAt);
  const [closed, setClosed] = useState<Record<string, boolean>>({});
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [kidsClosed, setKidsClosed] = useState<Record<string, boolean>>({});
  const [kidsAllShown, setKidsAllShown] = useState<Record<string, boolean>>({});
  const { armed, trigger } = useConfirmAction();

  const archiveGroup = (group: Group) => {
    void Promise.allSettled(group.sessions.map((s) => archive(s.id, true)));
  };

  const kidsOf = (id: string) => sessions.filter((s) => s.parent_id === id && !s.archived);
  const busy = (s: Session) => s.status === "running" || s.status === "waiting_approval";

  const row = (s: Session, flat = false) => {
    const kids = flat ? [] : kidsOf(s.id);
    const open = !kidsClosed[s.id];
    const idleKids = kids.filter((k) => !busy(k));
    const isPriorityKid = (k: Session) => busy(k) || k.unread || k.id === activeId;
    const quietIdle = kids.filter((k) => !isPriorityKid(k));
    const showAllKids = Boolean(kidsAllShown[s.id]);
    const hiddenIdleCount = showAllKids ? 0 : Math.max(0, quietIdle.length - KID_PREVIEW);
    const visibleQuietIds = new Set(
      (showAllKids ? quietIdle : quietIdle.slice(0, KID_PREVIEW)).map((k) => k.id),
    );
    const visibleKids = kids.filter((k) => isPriorityKid(k) || visibleQuietIds.has(k.id));
    const archiveIdleKids = () => {
      void Promise.allSettled(idleKids.map((k) => archive(k.id, true)));
    };
    const rowProps = {
      active: !props.narrow && s.id === activeId,
      unread: s.unread,
      pinned: s.pinned_at !== null,
      runStartedAt: runStartedAt[s.id] ?? null,
      onSelect: () => selectSession(s.id),
      onPin: () => void pin(s.id, s.pinned_at === null),
      onArchive: () => void archive(s.id, !s.archived),
    };
    return (
      <div key={s.id}>
        <SessionRow
          session={s}
          kid={flat && Boolean(s.parent_id)}
          {...rowProps}
          kids={{
            running: kids.filter(busy).length,
            total: kids.length,
            idle: idleKids.length,
            open,
            onToggle: () => setKidsClosed((m) => ({ ...m, [s.id]: open })),
            onArchiveIdle: archiveIdleKids,
          }}
        />
        {open ? (
          <>
            {visibleKids.map((k) => (
              <SessionRow
                key={k.id}
                session={k}
                kid
                active={!props.narrow && k.id === activeId}
                unread={k.unread}
                pinned={false}
                runStartedAt={runStartedAt[k.id] ?? null}
                onSelect={() => selectSession(k.id)}
                onPin={() => undefined}
                onArchive={() => void archive(k.id, !k.archived)}
              />
            ))}
            {quietIdle.length > KID_PREVIEW ? (
              <button
                type="button"
                className={styles.kidMore}
                onClick={() => setKidsAllShown((m) => ({ ...m, [s.id]: !showAllKids }))}
              >
                {showAllKids ? "收起已完成子会话" : `其余 ${hiddenIdleCount} 个已完成子会话`}
              </button>
            ) : null}
          </>
        ) : null}
      </div>
    );
  };

  const q = props.query.trim().toLowerCase();
  if (q) {
    const hits = sessions.filter((s) =>
      `${titleOf(s)} ${s.cwd ?? ""} ${VENDOR_NAME[s.provider]}`.toLowerCase().includes(q),
    );
    return (
      <>
        <div className={styles.sec}>搜索结果</div>
        {hits.length ? (
          hits.map((s) => row(s, true))
        ) : (
          <div className={styles.empty}>没有匹配的会话</div>
        )}
      </>
    );
  }

  const top = sessions.filter((s) => !s.parent_id && !s.archived);
  const pins = top
    .filter((s) => s.pinned_at !== null)
    .sort((a, b) => (b.pinned_at ?? 0) - (a.pinned_at ?? 0));
  const groups = groupByDir(top.filter((s) => s.pinned_at === null));
  if (top.length === 0) return <div className={styles.empty}>暂无会话</div>;

  return (
    <>
      {pins.length ? <div className={styles.sec}>置顶</div> : null}
      {pins.map((s) => row(s))}
      {groups.some((g) => g.dir !== null) ? <div className={styles.sec}>项目</div> : null}
      {groups.map((g) => {
        const isClosed = Boolean(closed[g.key]);
        const shown = expanded[g.key] ? g.sessions : g.sessions.slice(0, PREVIEW);
        const waiting =
          isClosed &&
          g.sessions.some(
            (s) =>
              s.status === "waiting_approval" ||
              kidsOf(s.id).some((k) => k.status === "waiting_approval"),
          );
        return (
          <div key={g.key}>
            <div
              className={styles.group}
              title={g.dir ?? undefined}
              onClick={() => setClosed((m) => ({ ...m, [g.key]: !isClosed }))}
            >
              <Icon name={isClosed ? "folder" : "chevD"} size={15} className={styles.groupIco} />
              <span className={styles.groupName}>{g.name}</span>
              {waiting ? <StatusDot tone="waiting" /> : null}
              <span className={styles.groupActs} onClick={(e) => e.stopPropagation()}>
                {armed === g.key ? (
                  <Button
                    size="xs"
                    variant="danger"
                    onClick={() => trigger(g.key, () => archiveGroup(g))}
                  >
                    确认({g.sessions.length})
                  </Button>
                ) : (
                  <IconButton
                    size="row"
                    className={styles.groupAct}
                    title={`归档「${g.name}」全部 ${g.sessions.length} 个会话`}
                    onClick={() => trigger(g.key, () => archiveGroup(g))}
                  >
                    <Icon name="archive" size={14} />
                  </IconButton>
                )}
                <IconButton
                  size="row"
                  className={styles.groupAct}
                  title="新建会话"
                  onClick={() => openDialog({ kind: "new", dir: g.dir, noDir: g.dir === null })}
                >
                  <Icon name="plus" size={15} />
                </IconButton>
              </span>
            </div>
            {isClosed ? null : (
              <>
                {shown.map((s) => row(s))}
                {g.sessions.length > PREVIEW ? (
                  <button
                    type="button"
                    className={styles.more}
                    onClick={() => setExpanded((m) => ({ ...m, [g.key]: !m[g.key] }))}
                  >
                    {expanded[g.key] ? "收起" : "更多"}
                  </button>
                ) : null}
              </>
            )}
          </div>
        );
      })}
    </>
  );
}
