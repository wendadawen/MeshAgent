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
import { useMountedRef } from "../../components/asyncHooks";
import { archive, ensureLoaded, pin, reorderPinned, selectSession } from "../../state/actions";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { escapeCssIdent, RPC_FANOUT_CONCURRENCY, runWithConcurrency } from "../../lib/utils";
import { baseName, titleOf } from "../../lib/format";
import { sessionById, sessionGroups } from "../../state/sessionIndex";
import { toast, useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { useConfirmAction } from "../hooks";
import { NoHubPrompt } from "../NoHubPrompt";
import { ArchiveConfirmDialog, buildArchivePlan, type ArchivePlan } from "./archiveConfirm";
import {
  selectVisibleSidebarChildren,
  SidebarChildList,
  sliceSidebarChildren,
  type ChildListMode,
} from "./ChildSessionRow";
import { PinnedList } from "./PinnedList";
import { buildGroupShownAndOffsets, SessionGroupCard, type SessionGroup } from "./SessionGroupCard";
import { SessionRow, sessionRowHeight } from "./SessionRow";
import rowStyles from "./SessionRow.module.css";
import { collectShiftGuardEntries, createSidebarShiftGuard } from "./shiftGuard";
import { SidebarVirtualList } from "./SidebarVirtualList";
import {
  mergeContentSearchHits,
  searchMainSessions,
  useSessionContentSearch,
} from "./useSessionContentSearch";
import styles from "./SessionList.module.css";

const CONTENT_SEARCH_LIMIT = 16;

function projectNameOf(s: Session): string {
  return s.cwd ? baseName(s.cwd) : "无项目";
}

function groupByDir(list: Session[]): SessionGroup[] {
  const map = new Map<string, SessionGroup>();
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

export function SessionList(props: {
  query: string;
  narrow: boolean;
  scrollRef?: RefObject<HTMLDivElement | null>;
}) {
  const fallbackScrollRef = useRef<HTMLDivElement | null>(null);
  const scrollRef = props.scrollRef ?? fallbackScrollRef;
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const sessions = useMesh((s) => s.sessions);
  const collabs = useMesh((s) => s.collabs);
  const activeId = useMesh((s) => (s.mode === "chat" ? s.activeId : null));
  const effectiveActiveId = useMemo(() => {
    if (!activeId) return null;
    return sessionById(sessions, activeId)?.parent_id ?? activeId;
  }, [activeId, sessions]);
  const runStartedAt = useMesh((s) => s.runStartedAt);
  const [closed, setClosed] = useState<Record<string, boolean>>({});
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const [childModes, setChildModes] = useState<Record<string, ChildListMode>>({});
  const [checkingArchive, setCheckingArchive] = useState(false);
  const checkingArchiveRef = useRef(false);
  const [pendingArchive, setPendingArchive] = useState<{
    plan: ArchivePlan;
    epoch: number;
    hubId: string | null;
  } | null>(null);
  const pendingArchiveRef = useRef(pendingArchive);
  pendingArchiveRef.current = pendingArchive;
  const mountedRef = useMountedRef();
  const checkSeqRef = useRef(0);
  const shiftGuardRef = useRef(createSidebarShiftGuard());
  const userLayoutChangeRef = useRef(false);
  const lastExpandedActiveRef = useRef<string | null>(null);
  const lastScrolledActiveRef = useRef<string | null>(null);
  const { armed, trigger, disarm } = useConfirmAction();

  useEffect(() => {
    checkSeqRef.current += 1;
    checkingArchiveRef.current = false;
    setCheckingArchive(false);
    setPendingArchive(null);
    setClosed({});
    setExpanded({});
    setChildModes({});
    shiftGuardRef.current.reset();
    lastExpandedActiveRef.current = null;
    lastScrolledActiveRef.current = null;
    disarm();
  }, [hubId, disarm]);

  // 断线/重连后复位整组归档二次确认危险态，避免重连恢复后误点直接归档（V50-009）。
  useEffect(() => {
    if (!connected) disarm();
  }, [connected, disarm]);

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

  const visibleChildrenByParent = useMemo(
    () => selectVisibleSidebarChildren(sessions, collabs, activeId),
    [sessions, collabs, activeId],
  );
  const childCountsByParent = useMemo(() => {
    const map = new Map<string, number>();
    for (const [pid, list] of visibleChildrenByParent) {
      if (list.length === 0) continue;
      const { shown, hasToggle } = sliceSidebarChildren(
        list,
        childModes[pid] ?? "collapsed",
        activeId,
      );
      map.set(pid, shown.length + (hasToggle ? 1 : 0));
    }
    return map;
  }, [visibleChildrenByParent, childModes, activeId]);

  useEffect(() => {
    if (!activeId || !effectiveActiveId || activeId === effectiveActiveId) return;
    setChildModes((m) =>
      (m[effectiveActiveId] ?? "collapsed") === "collapsed"
        ? { ...m, [effectiveActiveId]: "preview" }
        : m,
    );
  }, [activeId, effectiveActiveId]);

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
  }, [
    sessions,
    collabs,
    closed,
    expanded,
    childModes,
    props.query,
    props.narrow,
    effectiveActiveId,
    scrollRef,
  ]);

  const archiveIds = useCallback(
    (ids: string[], epoch: number): Promise<void> =>
      runWithConcurrency(
        ids,
        RPC_FANOUT_CONCURRENCY,
        (id) => archive(id, true),
        () => isHubEpoch(epoch),
      ),
    [],
  );

  const requestArchive = useCallback(
    async (targets: Session[], title: string) => {
      if (
        checkingArchiveRef.current ||
        pendingArchiveRef.current !== null ||
        useMesh.getState().connection.state !== "connected"
      ) {
        return;
      }
      const epoch = currentHubEpoch();
      const requestHubId = useMesh.getState().hubId;
      const seq = (checkSeqRef.current += 1);
      checkingArchiveRef.current = true;
      setCheckingArchive(true);
      try {
        const plan = await buildArchivePlan(targets, title);
        if (!mountedRef.current || checkSeqRef.current !== seq || !isHubEpoch(epoch) || !plan) {
          return;
        }
        if (plan.reasons.length > 0) setPendingArchive({ plan, epoch, hubId: requestHubId });
        else await archiveIds(plan.sessionIds, epoch);
      } finally {
        if (checkSeqRef.current === seq) {
          checkingArchiveRef.current = false;
          if (mountedRef.current) setCheckingArchive(false);
        }
      }
    },
    [archiveIds, mountedRef],
  );

  const confirmArchive = useCallback(async () => {
    const current = pendingArchive;
    if (!current || checkingArchiveRef.current) return;
    setPendingArchive(null);
    if (!isHubEpoch(current.epoch)) {
      if (useMesh.getState().hubId === current.hubId) {
        toast("连接已重新建立，归档确认已失效，请重新确认", "alert");
      }
      return;
    }
    const liveSessions = useMesh.getState().sessions;
    const remainingIds = current.plan.sessionIds.filter((id) => {
      const s = sessionById(liveSessions, id);
      return Boolean(s && !s.archived);
    });
    if (remainingIds.length === 0) return;
    const seq = (checkSeqRef.current += 1);
    checkingArchiveRef.current = true;
    setCheckingArchive(true);
    try {
      await archiveIds(remainingIds, current.epoch);
    } finally {
      if (checkSeqRef.current === seq) {
        checkingArchiveRef.current = false;
        if (mountedRef.current) setCheckingArchive(false);
      }
    }
  }, [pendingArchive, archiveIds, mountedRef]);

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

  const handleSelect = useCallback((sessionId: string) => selectSession(sessionId), []);
  const handleToggleClosed = useCallback(
    (key: string, nextClosed: boolean) => {
      markUserLayoutChange();
      setClosed((m) => ({ ...m, [key]: nextClosed }));
    },
    [markUserLayoutChange],
  );
  const handleToggleExpanded = useCallback(
    (key: string, nextExpanded: boolean) => {
      markUserLayoutChange();
      setExpanded((m) => ({ ...m, [key]: nextExpanded }));
    },
    [markUserLayoutChange],
  );
  const handleChildMode = useCallback(
    (parentId: string, next: ChildListMode) => {
      markUserLayoutChange();
      setChildModes((m) => ({ ...m, [parentId]: next }));
    },
    [markUserLayoutChange],
  );
  const handleTriggerGroupArchive = useCallback(
    (group: SessionGroup) => trigger(group.key, () => requestArchive(group.sessions, group.name)),
    [trigger, requestArchive],
  );

  const effectiveNoteOf = (s: Session, note?: string) => {
    if (note !== undefined) return note;
    if (s.archived) return undefined;
    if (s.pending_summary) return s.pending_summary;
    return waitingCollabParents.has(s.id)
      ? (waitingCollabNotes.get(s.id) ?? "协作等待审批或回答")
      : undefined;
  };

  const archiveBusy = checkingArchive || pendingArchive !== null;

  const row = (
    s: Session,
    note?: string,
    twoLine?: boolean,
    project?: string,
    showChildren = false,
  ) => {
    const waitingCollab = !s.archived && waitingCollabParents.has(s.id);
    const kids = showChildren && !s.archived ? visibleChildrenByParent.get(s.id) : undefined;
    const childIsActive = Boolean(
      !props.narrow && activeId && kids?.some((k) => k.session.id === activeId),
    );
    const parentNode = (
      <SessionRow
        key={s.id}
        session={s}
        active={!props.narrow && !childIsActive && s.id === effectiveActiveId}
        unread={s.unread}
        pinned={s.pinned_at !== null}
        runStartedAt={runStartedAt[s.id] ?? null}
        waitingCollab={waitingCollab}
        busyChildCount={s.archived ? 0 : (busyChildCounts.get(s.id) ?? 0)}
        project={project}
        note={effectiveNoteOf(s, note)}
        twoLine={twoLine}
        actionsDisabled={!connected || archiveBusy}
        onSelect={handleSelect}
        onPin={handlePin}
        onArchive={handleArchive}
        onPrefetch={handlePrefetch}
        onRowClickGuard={handleRowClickGuard}
      />
    );
    if (!kids || kids.length === 0) return parentNode;
    return (
      <div key={s.id} className={rowStyles.rowBundle} data-row-bundle="">
        {parentNode}
        <SidebarChildList
          items={kids}
          mode={childModes[s.id] ?? "collapsed"}
          narrow={props.narrow}
          activeId={activeId}
          runStartedAt={runStartedAt}
          onSelect={handleSelect}
          onPrefetch={handlePrefetch}
          onModeChange={(next) => handleChildMode(s.id, next)}
        />
      </div>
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
      onConfirm={() => void confirmArchive()}
    />
  ) : null;

  const trimmedQuery = props.query.trim();
  const q = trimmedQuery.toLowerCase();

  // 通过快捷键/通知/待处理切换会话时，自动展开所属项目分组一次并将高亮行最小入屏。
  // 清空搜索词不重置已处理记录，且虚拟化离屏行同样记为已展开，防止手动折叠后反复回弹（V50-553 / V50-554）。
  useEffect(() => {
    if (!effectiveActiveId) {
      lastExpandedActiveRef.current = null;
      lastScrolledActiveRef.current = null;
      return;
    }
    if (q) return;
    if (lastExpandedActiveRef.current !== effectiveActiveId) {
      lastExpandedActiveRef.current = effectiveActiveId;
      const ownerGroup = groups.find((g) => g.sessions.some((s) => s.id === effectiveActiveId));
      if (ownerGroup && closed[ownerGroup.key]) {
        markUserLayoutChange();
        setClosed((m) => (m[ownerGroup.key] ? { ...m, [ownerGroup.key]: false } : m));
        return;
      }
    }
    const focusId = activeId ?? effectiveActiveId;
    if (lastScrolledActiveRef.current === focusId) return;
    const root = scrollRef.current;
    const findNode = (id: string) => {
      const sel = `[data-session-id="${escapeCssIdent(id)}"]`;
      return root ? root.querySelector<HTMLElement>(sel) : document.querySelector<HTMLElement>(sel);
    };
    const target = findNode(focusId) ?? findNode(effectiveActiveId);
    if (target) {
      lastScrolledActiveRef.current = focusId;
      target.scrollIntoView?.({ block: "nearest" });
      return;
    }
    if (!root) return;
    const ownerGroup = groups.find((g) => g.sessions.some((s) => s.id === effectiveActiveId));
    if (!ownerGroup || closed[ownerGroup.key]) return;
    const rowsEl = root.querySelector<HTMLElement>(
      `[data-group-key="${escapeCssIdent(ownerGroup.key)}"] [data-group-rows]`,
    );
    if (!rowsEl) return;
    const { shown, rowOffsets } = buildGroupShownAndOffsets(
      ownerGroup,
      Boolean(expanded[ownerGroup.key]),
      props.narrow,
      effectiveActiveId,
      waitingCollabParents,
      busyCollabParents,
      childCountsByParent,
    );
    const idx = shown.findIndex((s) => s.id === effectiveActiveId);
    if (idx < 0) return;
    const padTop = Number.parseFloat(window.getComputedStyle(rowsEl).paddingTop) || 0;
    const baseTop =
      rowsEl.getBoundingClientRect().top -
      root.getBoundingClientRect().top +
      root.scrollTop +
      padTop;
    const rowTop = rowOffsets[idx] ?? 0;
    const rowBottom = rowOffsets[idx + 1] ?? rowTop;
    root.scrollTop = Math.max(0, baseTop + (rowTop + rowBottom) / 2 - root.clientHeight / 2);
    lastScrolledActiveRef.current = focusId;
  }, [
    activeId,
    effectiveActiveId,
    q,
    closed,
    expanded,
    groups,
    pins,
    props.narrow,
    waitingCollabParents,
    busyCollabParents,
    childCountsByParent,
    scrollRef,
    markUserLayoutChange,
  ]);
  const hits = useMemo(() => (q ? searchMainSessions(sessions, q) : []), [q, sessions]);
  const {
    hits: ftsHits,
    loading: ftsLoading,
    settledQuery,
    truncated: ftsTruncated,
  } = useSessionContentSearch(props.query, Boolean(q), true, CONTENT_SEARCH_LIMIT);
  const contentHits = useMemo(() => {
    if (!q || settledQuery !== trimmedQuery || ftsHits.length === 0) return [];
    const seen = new Set(hits.map((h) => h.session.id));
    return mergeContentSearchHits(sessions, ftsHits, seen);
  }, [q, trimmedQuery, settledQuery, ftsHits, hits, sessions]);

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
            {ftsTruncated ? (
              <div className={styles.sec}>
                仅显示前 {CONTENT_SEARCH_LIMIT} 条对话命中，请输入更精确的关键词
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
        <div className={styles.empty}>
          {hubId ? "暂无会话" : props.narrow ? <NoHubPrompt /> : null}
        </div>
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
            enabled={connected && !archiveBusy}
            renderItem={(s) => row(s, undefined, true, projectNameOf(s), true)}
            onReorder={handleReorderPinned}
          />
        </div>
      ) : null}
      {groups.some((g) => g.dir !== null) ? <div className={styles.sec}>项目</div> : null}
      {groups.map((g) => (
        <SessionGroupCard
          key={g.key}
          group={g}
          closed={Boolean(closed[g.key])}
          expanded={Boolean(expanded[g.key])}
          narrow={props.narrow}
          online={connected}
          checkingArchive={archiveBusy}
          armed={armed === g.key}
          activeId={effectiveActiveId}
          waitingCollabParents={waitingCollabParents}
          busyCollabParents={busyCollabParents}
          childCountsByParent={childCountsByParent}
          scrollRef={scrollRef}
          onToggleClosed={handleToggleClosed}
          onToggleExpanded={handleToggleExpanded}
          onTriggerArchive={handleTriggerGroupArchive}
          renderRow={(s) => row(s, undefined, undefined, undefined, true)}
        />
      ))}
      {modal}
    </>
  );
}
