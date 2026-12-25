// 侧栏会话列表：仅按顶层主会话组织，搜索归并协作记录到原主会话，归档前整体确认活跃工作。

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type RefObject,
} from "react";
import { Icon } from "../../components/Icon";
import { useMountedRef } from "../../components/asyncHooks";
import { Button, IconButton, StatusDot, type DotTone } from "../../components/controls";
import {
  archive,
  ensureLoaded,
  openNewChat,
  pin,
  reorderPinned,
  selectSession,
} from "../../state/actions";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { RPC_FANOUT_CONCURRENCY, runWithConcurrency } from "../../state/concurrency";
import { baseName, titleOf, VENDOR_NAME } from "../../state/format";
import { isInteractive } from "../../state/reconnectGrace";
import { sessionById, sessionGroups } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { attentionOf } from "../../state/triage";
import type { Session } from "../../state/types";
import { useConfirmAction } from "../hooks";
import { ArchiveConfirmDialog, buildArchivePlan, type ArchivePlan } from "./archiveConfirm";
import { PinnedList } from "./PinnedList";
import { SessionRow, sessionRowHeight } from "./SessionRow";
import { collectShiftGuardEntries, createSidebarShiftGuard } from "./shiftGuard";
import { SidebarVirtualList } from "./SidebarVirtualList";
import { useSessionContentSearch } from "./useSessionContentSearch";
import styles from "./Sidebar.module.css";

const PREVIEW = 3;

interface Group {
  key: string;
  name: string;
  dir: string | null;
  sessions: Session[];
}

function projectNameOf(s: Session): string {
  return s.cwd ? baseName(s.cwd) : "无项目";
}

function groupByDir(list: Session[]): Group[] {
  const map = new Map<string, Group>();
  for (const s of list) {
    const key = s.cwd ?? "";
    const g = map.get(key) ?? {
      key,
      name: projectNameOf(s),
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
export function searchMainSessions(
  sessions: Session[],
  q: string,
): { session: Session; note?: string }[] {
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

export function SessionList(props: {
  query: string;
  narrow: boolean;
  scrollRef?: RefObject<HTMLDivElement | null>;
}) {
  const fallbackScrollRef = useRef<HTMLDivElement | null>(null);
  const scrollRef = props.scrollRef ?? fallbackScrollRef;
  const hubId = useMesh((s) => s.hubId);
  const online = useMesh(isInteractive);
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
  const mountedRef = useMountedRef();
  const checkSeqRef = useRef(0);
  const shiftGuardRef = useRef(createSidebarShiftGuard());
  const userLayoutChangeRef = useRef(false);
  const { armed, trigger, disarm } = useConfirmAction();

  useEffect(() => {
    checkSeqRef.current += 1;
    checkingArchiveRef.current = false;
    setCheckingArchive(false);
    setPendingArchive(null);
    shiftGuardRef.current.reset();
    disarm();
  }, [hubId, disarm]);

  const markUserLayoutChange = useCallback(() => {
    userLayoutChangeRef.current = true;
    shiftGuardRef.current.clearLocks();
  }, []);

  useEffect(() => {
    markUserLayoutChange();
  }, [props.query, markUserLayoutChange]);

  const {
    top,
    waitingParents: waitingCollabParents,
    busyParents: busyCollabParents,
  } = sessionGroups(sessions);

  const { busyChildCounts, waitingCollabNotes } = useMemo(() => {
    const counts = new Map<string, number>();
    const waitNotes = new Map<string, string>();
    for (const s of sessions) {
      if (s.archived || !s.parent_id) continue;
      if (s.status === "running" || s.status === "waiting_approval") {
        counts.set(s.parent_id, (counts.get(s.parent_id) ?? 0) + 1);
      }
      if (s.status === "waiting_approval" && !waitNotes.has(s.parent_id)) {
        waitNotes.set(
          s.parent_id,
          s.pending_summary ? `协作待处理：${s.pending_summary}` : "协作等待审批或回答",
        );
      }
    }
    return { busyChildCounts: counts, waitingCollabNotes: waitNotes };
  }, [sessions]);

  const handlePrefetch = useCallback((sessionId: string) => {
    if (useMesh.getState().connection.state !== "connected") return;
    void ensureLoaded(sessionId);
  }, []);

  const handleRowClickGuard = useCallback(
    (sessionId: string, detail: number) =>
      shiftGuardRef.current.shouldBlockClick(sessionId, detail),
    [],
  );

  useLayoutEffect(() => {
    const container = scrollRef.current;
    if (!container) return;
    const entries = collectShiftGuardEntries(container);
    const userInitiated = userLayoutChangeRef.current;
    userLayoutChangeRef.current = false;
    shiftGuardRef.current.record(entries, userInitiated);
  });

  const archiveIds = (ids: string[]) => {
    const epoch = currentHubEpoch();
    void runWithConcurrency(
      ids,
      RPC_FANOUT_CONCURRENCY,
      (id) => archive(id, true),
      () => isHubEpoch(epoch),
    );
  };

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

  const handlePin = useCallback(
    (sessionId: string) => {
      const state = useMesh.getState();
      const target = sessionById(state.sessions, sessionId);
      if (!target || state.connection.state !== "connected") return;
      markUserLayoutChange();
      void pin(sessionId, target.pinned_at === null);
    },
    [markUserLayoutChange],
  );

  const handleReorderPinned = useCallback(
    (sessionIds: string[]) => {
      if (useMesh.getState().connection.state !== "connected") return;
      markUserLayoutChange();
      void reorderPinned(sessionIds);
    },
    [markUserLayoutChange],
  );

  const handleArchive = useCallback(
    (sessionId: string) => {
      const state = useMesh.getState();
      const target = sessionById(state.sessions, sessionId);
      if (!target || state.connection.state !== "connected") return;
      markUserLayoutChange();
      if (target.archived) void archive(sessionId, false);
      else void requestArchive([target], titleOf(target));
    },
    [requestArchive, markUserLayoutChange],
  );

  const effectiveNoteOf = (s: Session, note?: string) => {
    const waitingCollab = !s.archived && waitingCollabParents.has(s.id);
    return (
      note ??
      (!s.archived && s.status === "waiting_approval" && s.pending_summary
        ? s.pending_summary
        : waitingCollab
          ? (waitingCollabNotes.get(s.id) ?? "协作等待审批或回答")
          : undefined)
    );
  };

  const row = (s: Session, note?: string, twoLine?: boolean, project?: string) => {
    const waitingCollab = !s.archived && waitingCollabParents.has(s.id);
    const effectiveNote = effectiveNoteOf(s, note);
    return (
      <SessionRow
        key={s.id}
        session={s}
        active={!props.narrow && s.id === activeId}
        unread={s.unread}
        pinned={s.pinned_at !== null}
        runStartedAt={runStartedAt[s.id] ?? null}
        waitingCollab={waitingCollab}
        busyChildCount={s.archived ? 0 : (busyChildCounts.get(s.id) ?? 0)}
        project={project}
        note={effectiveNote}
        twoLine={twoLine}
        actionsDisabled={!online || checkingArchive}
        onSelect={handleSelect}
        onPin={handlePin}
        onArchive={handleArchive}
        onPrefetch={handlePrefetch}
        onRowClickGuard={handleRowClickGuard}
      />
    );
  };

  const { pins, groups } = useMemo(() => {
    const nextPins: Session[] = [];
    const rest: Session[] = [];
    for (const s of top) {
      if (s.pinned_at !== null) nextPins.push(s);
      else rest.push(s);
    }
    nextPins.sort((a, b) => (b.pinned_at ?? 0) - (a.pinned_at ?? 0));
    return { pins: nextPins, groups: groupByDir(rest) };
  }, [top]);

  const modal = pendingArchive ? (
    <ArchiveConfirmDialog
      plan={pendingArchive.plan}
      onCancel={() => setPendingArchive(null)}
      onConfirm={confirmArchive}
    />
  ) : null;

  const q = props.query.trim().toLowerCase();
  const hits = useMemo(() => (q ? searchMainSessions(sessions, q) : []), [q, sessions]);
  const { hits: ftsHits, loading: ftsLoading } = useSessionContentSearch(
    props.query,
    Boolean(q),
    true,
    16,
  );
  const contentHits = useMemo(() => {
    if (!q || ftsHits.length === 0) return [];
    const seen = new Set(hits.map((h) => h.session.id));
    const out: { session: Session; note: string }[] = [];
    for (const hit of ftsHits) {
      if (seen.has(hit.session_id)) continue;
      const matched = sessionById(sessions, hit.session_id);
      if (!matched || matched.parent_id) continue;
      seen.add(matched.id);
      const prefix = matched.archived ? "已归档 · " : "";
      out.push({ session: matched, note: `${prefix}${hit.snippet || "对话内容命中"}` });
    }
    return out;
  }, [q, ftsHits, hits, sessions]);
  const needsHuman = useCallback(
    (s: Session) => s.status === "waiting_approval" || waitingCollabParents.has(s.id),
    [waitingCollabParents],
  );

  if (q) {
    const empty = hits.length === 0 && contentHits.length === 0 && !ftsLoading;
    return (
      <>
        {hits.length > 0 ? (
          <>
            <div className={styles.sec}>搜索结果</div>
            <div className={styles.cardGroup}>
              <SidebarVirtualList
                items={hits}
                rowHeight={sessionRowHeight(props.narrow, true)}
                scrollRef={scrollRef}
                renderItem={(h) => row(h.session, h.note, true, projectNameOf(h.session))}
              />
            </div>
          </>
        ) : null}
        {contentHits.length > 0 || ftsLoading ? (
          <>
            <div className={styles.sec}>
              {ftsLoading && contentHits.length === 0 ? "正在检索对话内容…" : "对话内容命中"}
            </div>
            {contentHits.length > 0 ? (
              <div className={styles.cardGroup}>
                {contentHits.map((h) => row(h.session, h.note, true, projectNameOf(h.session)))}
              </div>
            ) : null}
          </>
        ) : null}
        {empty ? <div className={styles.empty}>没有匹配的会话</div> : null}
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

  return (
    <>
      {pins.length ? <div className={styles.sec}>置顶</div> : null}
      {pins.length ? (
        <div className={styles.cardGroup}>
          <PinnedList
            items={pins}
            enabled={online && !checkingArchive}
            renderItem={(s) => row(s, undefined, true, projectNameOf(s))}
            onReorder={handleReorderPinned}
          />
        </div>
      ) : null}
      {groups.some((g) => g.dir !== null) ? <div className={styles.sec}>项目</div> : null}
      {groups.map((g) => {
        const isClosed = Boolean(closed[g.key]);
        const isExpanded = Boolean(expanded[g.key]);
        const mustKeep = (s: Session) =>
          needsHuman(s) ||
          s.status === "running" ||
          busyCollabParents.has(s.id) ||
          s.unread ||
          s.id === activeId;
        const shown = isExpanded
          ? g.sessions
          : g.sessions.filter((s, idx) => idx < PREVIEW || mustKeep(s));
        const hasToggle = isExpanded
          ? g.sessions.length > PREVIEW
          : shown.length < g.sessions.length;
        const groupAttention = (() => {
          if (!isClosed) return { tone: null as DotTone | null, count: 0, title: "" };
          let waitCount = 0;
          let errCount = 0;
          let unreadCount = 0;
          let runCount = 0;
          for (const s of g.sessions) {
            const att = attentionOf(s, waitingCollabParents.has(s.id), busyCollabParents.has(s.id));
            if (att === "waiting") waitCount += 1;
            else if (att === "error") errCount += 1;
            else if (att === "unread") unreadCount += 1;
            else if (att === "running") runCount += 1;
          }
          const parts: string[] = [];
          if (waitCount > 0) parts.push(`${waitCount} 个待处理`);
          if (errCount > 0) parts.push(`${errCount} 个失败未读`);
          if (unreadCount > 0) parts.push(`${unreadCount} 个未读`);
          if (runCount > 0) parts.push(`${runCount} 个运行中`);
          const title = parts.join(" · ");
          if (waitCount > 0) return { tone: "waiting" as DotTone, count: waitCount, title };
          if (errCount > 0) return { tone: "error" as DotTone, count: errCount, title };
          if (unreadCount > 0) return { tone: "unread" as DotTone, count: unreadCount, title };
          if (runCount > 0) return { tone: "running" as DotTone, count: runCount, title };
          return { tone: null as DotTone | null, count: 0, title: "" };
        })();
        return (
          <div key={g.key} className={styles.groupCard}>
            <div
              role="button"
              tabIndex={0}
              aria-expanded={!isClosed}
              className={isClosed ? styles.group : `${styles.group} ${styles.groupOpen}`}
              title={g.dir ?? undefined}
              onClick={() => {
                markUserLayoutChange();
                setClosed((m) => ({ ...m, [g.key]: !isClosed }));
              }}
              onKeyDown={(e) => {
                if (e.target !== e.currentTarget) return;
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  markUserLayoutChange();
                  setClosed((m) => ({ ...m, [g.key]: !isClosed }));
                }
              }}
            >
              <Icon name={isClosed ? "folder" : "chevD"} size={15} className={styles.groupIco} />
              <span className={styles.groupName}>{g.name}</span>
              {groupAttention.tone ? (
                <span className={styles.groupCount} title={groupAttention.title}>
                  <StatusDot tone={groupAttention.tone} />
                  <span>{groupAttention.count}</span>
                </span>
              ) : null}
              <span className={styles.groupActs} onClick={(e) => e.stopPropagation()}>
                {!props.narrow ? (
                  armed === g.key ? (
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
                  )
                ) : null}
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
              <div className={styles.groupRows}>
                {shown.map((s) => row(s))}
                {hasToggle ? (
                  <button
                    type="button"
                    className={styles.more}
                    onClick={() => {
                      markUserLayoutChange();
                      setExpanded((m) => ({ ...m, [g.key]: !isExpanded }));
                    }}
                  >
                    {isExpanded ? "收起" : `更多 (${g.sessions.length - shown.length})`}
                  </button>
                ) : null}
              </div>
            )}
          </div>
        );
      })}
      {modal}
    </>
  );
}
