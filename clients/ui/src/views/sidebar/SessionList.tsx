// 侧栏会话列表：仅按顶层主会话组织，搜索归并协作记录到原主会话，归档前整体确认活跃工作。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton, StatusDot } from "../../components/controls";
import { archive, openNewChat, pin, selectSession } from "../../state/actions";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { baseName, titleOf, VENDOR_NAME } from "../../state/format";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { useConfirmAction } from "../hooks";
import { ArchiveConfirmDialog, buildArchivePlan, type ArchivePlan } from "./archiveConfirm";
import { SessionRow } from "./SessionRow";
import styles from "./Sidebar.module.css";

const PREVIEW = 3;

export type SessionViewFilter = "project" | "active" | "recent";

/** 顶层活跃会话：自身在跑或待审批、有未读，或底下还有未归档的忙子项。 */
export function isActiveTopSession(
  session: Session,
  busyChildParents: ReadonlySet<string>,
): boolean {
  return (
    !session.parent_id &&
    !session.archived &&
    (session.status === "running" ||
      session.status === "waiting_approval" ||
      session.unread ||
      busyChildParents.has(session.id))
  );
}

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
  return [...groups.filter((g) => g.dir !== null), ...groups.filter((g) => g.dir === null)];
}

function matchesQuery(s: Session, q: string): boolean {
  return `${titleOf(s)} ${s.cwd ?? ""} ${VENDOR_NAME[s.provider]}`.toLowerCase().includes(q);
}

/** 搜索同时检索主会话及其协作记录（含旧归档），结果统一收敛到原主会话。 */
function searchMainSessions(sessions: Session[], q: string): { session: Session; note?: string }[] {
  const topIds = new Set(sessions.filter((s) => !s.parent_id).map((s) => s.id));
  const kidHitsByParent = new Map<string, Session[]>();
  for (const s of sessions) {
    if (!s.parent_id || !topIds.has(s.parent_id) || !matchesQuery(s, q)) continue;
    const list = kidHitsByParent.get(s.parent_id) ?? [];
    list.push(s);
    kidHitsByParent.set(s.parent_id, list);
  }
  const hits: { session: Session; note?: string }[] = [];
  for (const s of sessions) {
    if (s.parent_id) continue;
    const kidHits = kidHitsByParent.get(s.id);
    if (!matchesQuery(s, q) && !kidHits?.length) continue;
    let note: string | undefined;
    if (kidHits?.length) {
      const prefix = s.archived ? "已归档 · 含协作" : "含协作";
      note =
        kidHits.length === 1
          ? `${prefix}：${titleOf(kidHits[0])}`
          : `${prefix}：${titleOf(kidHits[0])} 等 ${kidHits.length} 项`;
    } else if (s.archived) {
      note = "已归档";
    }
    hits.push({ session: s, note });
  }
  return hits;
}

export function SessionList(props: { query: string; filter?: SessionViewFilter; narrow: boolean }) {
  const filter = props.filter ?? "project";
  const hubId = useMesh((s) => s.hubId);
  const online = useMesh((s) => s.connection.state === "connected");
  const sessions = useMesh((s) => s.sessions);
  const activeId = useMesh((s) => (s.mode === "chat" ? s.activeId : null));
  const runStartedAt = useMesh((s) => s.runStartedAt);
  const [closed, setClosed] = useState<Record<string, boolean>>({});
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [checkingArchive, setCheckingArchive] = useState(false);
  const checkingArchiveRef = useRef(false);
  const [pendingArchive, setPendingArchive] = useState<{ plan: ArchivePlan; epoch: number } | null>(
    null,
  );
  const mountedRef = useRef(true);
  const checkSeqRef = useRef(0);
  const { armed, trigger, disarm } = useConfirmAction();

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    checkSeqRef.current += 1;
    checkingArchiveRef.current = false;
    setCheckingArchive(false);
    setPendingArchive(null);
    disarm();
  }, [hubId, disarm]);

  const { waitingCollabParents, busyCollabParents } = useMemo(() => {
    const waiting = new Set<string>();
    const busy = new Set<string>();
    for (const s of sessions) {
      if (!s.parent_id || s.archived) continue;
      if (s.status === "waiting_approval") {
        waiting.add(s.parent_id);
        busy.add(s.parent_id);
      } else if (s.status === "running") {
        busy.add(s.parent_id);
      }
    }
    return { waitingCollabParents: waiting, busyCollabParents: busy };
  }, [sessions]);

  const archiveIds = (ids: string[]) => void Promise.allSettled(ids.map((id) => archive(id, true)));

  const requestArchive = useCallback(async (targets: Session[], title: string) => {
    if (checkingArchiveRef.current || useMesh.getState().connection.state !== "connected") return;
    const epoch = currentHubEpoch();
    const seq = (checkSeqRef.current += 1);
    checkingArchiveRef.current = true;
    setCheckingArchive(true);
    try {
      const plan = await buildArchivePlan(targets, title);
      if (!mountedRef.current || checkSeqRef.current !== seq || !isHubEpoch(epoch) || !plan) return;
      if (plan.reasons.length > 0) setPendingArchive({ plan, epoch });
      else archiveIds(plan.sessionIds);
    } finally {
      if (checkSeqRef.current === seq) {
        checkingArchiveRef.current = false;
        if (mountedRef.current) setCheckingArchive(false);
      }
    }
  }, []);

  const confirmArchive = () => {
    const current = pendingArchive;
    setPendingArchive(null);
    if (current && isHubEpoch(current.epoch)) archiveIds(current.plan.sessionIds);
  };

  const handleSelect = useCallback((sessionId: string) => {
    selectSession(sessionId);
  }, []);

  const handlePin = useCallback((sessionId: string) => {
    const target = useMesh.getState().sessions.find((item) => item.id === sessionId);
    if (!target || useMesh.getState().connection.state !== "connected") return;
    void pin(sessionId, target.pinned_at === null);
  }, []);

  const handleArchive = useCallback(
    (sessionId: string) => {
      const target = useMesh.getState().sessions.find((item) => item.id === sessionId);
      if (!target || useMesh.getState().connection.state !== "connected") return;
      if (target.archived) void archive(sessionId, false);
      else void requestArchive([target], titleOf(target));
    },
    [requestArchive],
  );

  const row = (s: Session, note?: string) => (
    <SessionRow
      key={s.id}
      session={s}
      active={!props.narrow && s.id === activeId}
      unread={s.unread}
      pinned={s.pinned_at !== null}
      runStartedAt={runStartedAt[s.id] ?? null}
      waitingCollab={!s.archived && waitingCollabParents.has(s.id)}
      note={note}
      actionsDisabled={!online || checkingArchive}
      onSelect={handleSelect}
      onPin={handlePin}
      onArchive={handleArchive}
    />
  );

  const { top, pins, groups } = useMemo(() => {
    const nextTop = sessions.filter((s) => !s.parent_id && !s.archived);
    const nextPins = nextTop
      .filter((s) => s.pinned_at !== null)
      .sort((a, b) => (b.pinned_at ?? 0) - (a.pinned_at ?? 0));
    const nextGroups = groupByDir(nextTop.filter((s) => s.pinned_at === null));
    return { top: nextTop, pins: nextPins, groups: nextGroups };
  }, [sessions]);

  const modal = pendingArchive ? (
    <ArchiveConfirmDialog
      plan={pendingArchive.plan}
      onCancel={() => setPendingArchive(null)}
      onConfirm={confirmArchive}
    />
  ) : null;

  const q = props.query.trim().toLowerCase();
  if (q) {
    const hits = searchMainSessions(sessions, q);
    return (
      <>
        <div className={styles.sec}>搜索结果</div>
        {hits.length ? (
          hits.map((h) => row(h.session, h.note))
        ) : (
          <div className={styles.empty}>没有匹配的会话</div>
        )}
        {modal}
      </>
    );
  }

  if (top.length === 0) {
    return (
      <>
        <div className={styles.empty}>暂无会话</div>
        {modal}
      </>
    );
  }

  const needsHuman = (s: Session) =>
    s.status === "waiting_approval" || waitingCollabParents.has(s.id);

  if (filter === "active") {
    const activeSessions = top
      .filter((s) => isActiveTopSession(s, busyCollabParents))
      .sort((a, b) => {
        const rank = (s: Session) =>
          needsHuman(s) ? 0 : s.status === "running" || busyCollabParents.has(s.id) ? 1 : 2;
        return rank(a) - rank(b) || b.updated_at - a.updated_at;
      });
    return (
      <>
        <div className={styles.sec}>活跃会话</div>
        {activeSessions.length ? (
          activeSessions.map((s) => row(s, s.cwd ? baseName(s.cwd) : "无项目"))
        ) : (
          <div className={styles.empty}>当前没有进行中或未读会话</div>
        )}
        {modal}
      </>
    );
  }

  if (filter === "recent") {
    const recentRest = top
      .filter((s) => s.pinned_at === null)
      .sort((a, b) => b.updated_at - a.updated_at);
    return (
      <>
        {pins.length ? <div className={styles.sec}>置顶</div> : null}
        {pins.map((s) => row(s, s.cwd ? baseName(s.cwd) : undefined))}
        {recentRest.length ? <div className={styles.sec}>最近活跃</div> : null}
        {recentRest.map((s) => row(s, s.cwd ? baseName(s.cwd) : undefined))}
        {modal}
      </>
    );
  }

  return (
    <>
      {pins.length ? <div className={styles.sec}>置顶</div> : null}
      {pins.map((s) => row(s))}
      {groups.some((g) => g.dir !== null) ? <div className={styles.sec}>项目</div> : null}
      {groups.map((g) => {
        const isClosed = Boolean(closed[g.key]);
        const isExpanded = Boolean(expanded[g.key]);
        const shown = isExpanded
          ? g.sessions
          : g.sessions.filter((s, idx) => idx < PREVIEW || needsHuman(s));
        const hasToggle = isExpanded
          ? g.sessions.length > PREVIEW
          : shown.length < g.sessions.length;
        const waiting = isClosed && g.sessions.some(needsHuman);
        return (
          <div key={g.key}>
            <div
              role="button"
              tabIndex={0}
              aria-expanded={!isClosed}
              className={styles.group}
              title={g.dir ?? undefined}
              onClick={() => setClosed((m) => ({ ...m, [g.key]: !isClosed }))}
              onKeyDown={(e) => {
                if (e.target !== e.currentTarget) return;
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  setClosed((m) => ({ ...m, [g.key]: !isClosed }));
                }
              }}
            >
              <Icon name={isClosed ? "folder" : "chevD"} size={15} className={styles.groupIco} />
              <span className={styles.groupName}>{g.name}</span>
              {waiting ? <StatusDot tone="waiting" /> : null}
              <span className={styles.groupActs} onClick={(e) => e.stopPropagation()}>
                {armed === g.key ? (
                  <Button
                    size="xs"
                    variant="danger"
                    disabled={!online || checkingArchive}
                    onClick={() => trigger(g.key, () => requestArchive(g.sessions, g.name))}
                  >
                    归档 {g.sessions.length}
                  </Button>
                ) : (
                  <IconButton
                    size="row"
                    className={styles.groupAct}
                    disabled={!online || checkingArchive}
                    title={`归档「${g.name}」全部 ${g.sessions.length} 个会话`}
                    onClick={() => trigger(g.key, () => requestArchive(g.sessions, g.name))}
                  >
                    <Icon name="archive" size={14} />
                  </IconButton>
                )}
                <IconButton
                  size="row"
                  className={styles.groupAct}
                  disabled={!online}
                  title="新建会话"
                  onClick={() => openNewChat({ dir: g.dir, noDir: g.dir === null })}
                >
                  <Icon name="plus" size={15} />
                </IconButton>
              </span>
            </div>
            {isClosed ? null : (
              <>
                {shown.map((s) => row(s))}
                {hasToggle ? (
                  <button
                    type="button"
                    className={styles.more}
                    onClick={() => setExpanded((m) => ({ ...m, [g.key]: !isExpanded }))}
                  >
                    {isExpanded ? "收起" : "更多"}
                  </button>
                ) : null}
              </>
            )}
          </div>
        );
      })}
      {modal}
    </>
  );
}
