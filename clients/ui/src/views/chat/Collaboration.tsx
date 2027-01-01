// 主对话协作区与工作区协作页：默认聚焦当前活跃批次并自动收纳已结清历史，支持单项停止与跳转。

import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { useKeyedLock } from "../../components/asyncHooks";
import type { CollabChild } from "../../protocol";
import { interrupt, selectSession } from "../../state/actions";
import {
  EMPTY_COLLAB,
  isCollabAllSettledAndHandled,
  partitionCollabChildren,
  summarizeCollab,
} from "../../state/collabModel";
import { refreshCollabIfDirty } from "../../state/collabRefresh";
import { useSession } from "../../state/selectors";
import { sessionById } from "../../state/sessionIndex";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { ChildRow, ParentFamilyRow, resolveChildState } from "./CollabRows";
import { anchorChatCollapse, releaseChatStick } from "./chatScrollInput";
import styles from "./Collaboration.module.css";

const EMPTY_OPEN_TURNS: Readonly<Record<string, boolean>> = {};
const EMPTY_SESSIONS: readonly Session[] = [];
const MAX_COLLAB_MEMORY = 32;

interface CollabViewMemory {
  open: boolean;
  showHistory: boolean;
  openChild: Record<string, boolean>;
  openTurnsByChild: Record<string, Record<string, boolean>>;
  scrollTop: number;
}

const collabMemory = new Map<string, CollabViewMemory>();

function cloneOpenTurns(
  src: Record<string, Record<string, boolean>> | undefined,
): Record<string, Record<string, boolean>> {
  const out: Record<string, Record<string, boolean>> = {};
  if (!src) return out;
  for (const [childId, turns] of Object.entries(src)) {
    const copy: Record<string, boolean> = {};
    for (const [turnId, val] of Object.entries(turns)) {
      if (val) copy[turnId] = true;
    }
    if (Object.keys(copy).length > 0) out[childId] = copy;
  }
  return out;
}

function readCollabMemory(key: string): CollabViewMemory | null {
  if (!key) return null;
  const hit = collabMemory.get(key);
  if (!hit) return null;
  collabMemory.delete(key);
  collabMemory.set(key, hit);
  return hit;
}

function writeCollabMemory(key: string, value: CollabViewMemory) {
  if (!key) return;
  const hasOpenChild = Object.values(value.openChild).some(Boolean);
  const hasOpenTurns = Object.values(value.openTurnsByChild).some((m) =>
    Object.values(m).some(Boolean),
  );
  if (!value.open && !value.showHistory && !hasOpenChild && !hasOpenTurns && value.scrollTop <= 0) {
    collabMemory.delete(key);
    return;
  }
  collabMemory.delete(key);
  collabMemory.set(key, {
    open: value.open,
    showHistory: value.showHistory,
    openChild: { ...value.openChild },
    openTurnsByChild: cloneOpenTurns(value.openTurnsByChild),
    scrollTop: Math.max(0, Math.round(value.scrollTop)),
  });
  while (collabMemory.size > MAX_COLLAB_MEMORY) {
    const oldest = collabMemory.keys().next().value;
    if (oldest === undefined) break;
    collabMemory.delete(oldest);
  }
}

export function clearCollabViewMemory() {
  collabMemory.clear();
}

/** 协作列表交互态（主对话底部卡片与工作区协作页共用）：脏快照刷新、展开态、停止锁与跳转。 */
function useCollabListState(
  session: Session,
  children: readonly CollabChild[],
  pageActive = true,
  metadataOnly = false,
  initial?: {
    showHistory?: boolean;
    openChild?: Record<string, boolean>;
    openTurnsByChild?: Record<string, Record<string, boolean>>;
  } | null,
  minimal = false,
  activeSessionId?: string,
) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const dirty = useMesh((s) => Boolean(s.collabDirty[session.id]));
  const openableKey = useMesh((s) => {
    let key = "";
    for (const c of children) {
      if (sessionById(s.sessions, c.child_id)) key += `${c.child_id}\0`;
    }
    return key;
  });
  const [showHistory, setShowHistory] = useState(() => Boolean(initial?.showHistory));
  const [openChild, setOpenChild] = useState<Record<string, boolean>>(() =>
    initial?.openChild ? { ...initial.openChild } : {},
  );
  const [openTurnsByChild, setOpenTurnsByChild] = useState<Record<string, Record<string, boolean>>>(
    () => cloneOpenTurns(initial?.openTurnsByChild),
  );
  const { busyKeys: stoppingChild, run: runStopChild } = useKeyedLock();

  useEffect(() => {
    if (pageActive && connected && dirty && !session.parent_id)
      void refreshCollabIfDirty(session.id);
  }, [pageActive, connected, dirty, session.id, session.parent_id]);

  const { active, history } = useMemo(() => {
    if (!metadataOnly) return partitionCollabChildren(children);
    const act: CollabChild[] = [];
    const hist: CollabChild[] = [];
    for (const child of children) {
      const st = resolveChildState(child, true);
      if (child.archived || st === "done") hist.push(child);
      else act.push(child);
    }
    return { active: act, history: hist };
  }, [children, metadataOnly]);
  const sessionIds = useMemo(
    () => (openableKey ? new Set(openableKey.slice(0, -1).split("\0")) : new Set<string>()),
    [openableKey],
  );
  const hasActiveBatch = active.length > 0;
  const activeInHistory = Boolean(
    activeSessionId && history.some((c) => c.child_id === activeSessionId),
  );

  const handleToggleChild = useCallback((childId: string) => {
    setOpenChild((m) => ({ ...m, [childId]: !m[childId] }));
  }, []);
  const handleToggleTurn = useCallback((childId: string, turnId: string) => {
    setOpenTurnsByChild((prev) => ({
      ...prev,
      [childId]: { ...prev[childId], [turnId]: !prev[childId]?.[turnId] },
    }));
  }, []);
  const handleStopChild = useCallback(
    (childId: string) => runStopChild(childId, () => interrupt(childId)),
    [runStopChild],
  );
  const handleOpenChild = useCallback((childId: string) => {
    selectSession(childId);
  }, []);

  const renderChildList = (list: CollabChild[], label: string) => (
    <ul className={styles.list} aria-label={label}>
      {list.map((child) => (
        <ChildRow
          key={child.child_id}
          hubId={hubId}
          parent={session}
          child={child}
          metadataOnly={metadataOnly}
          minimal={minimal}
          current={activeSessionId === child.child_id}
          open={Boolean(openChild[child.child_id])}
          openTurns={openTurnsByChild[child.child_id] ?? EMPTY_OPEN_TURNS}
          connected={connected}
          stopping={stoppingChild.has(child.child_id)}
          canOpen={sessionIds.has(child.child_id)}
          pageActive={pageActive}
          onToggleChild={handleToggleChild}
          onToggleTurn={handleToggleTurn}
          onStopChild={handleStopChild}
          onOpenChild={handleOpenChild}
        />
      ))}
    </ul>
  );

  return {
    active,
    history,
    hasActiveBatch,
    showHistory: showHistory || activeInHistory,
    setShowHistory,
    openChild,
    openTurnsByChild,
    renderChildList,
  };
}

export const Collaboration = memo(function Collaboration(props: {
  session: Session;
  active?: boolean;
}) {
  const { session } = props;
  const hubId = useMesh((s) => s.hubId);
  const children = useMesh((s) =>
    session.parent_id ? EMPTY_COLLAB : (s.collabs[session.id] ?? EMPTY_COLLAB),
  );
  if (session.parent_id || children.length === 0) {
    return null;
  }
  const memoryKey = `${hubId ?? ""}:${session.id}`;
  return (
    <CollaborationPanel
      key={memoryKey}
      memoryKey={memoryKey}
      session={session}
      childrenList={children}
      active={props.active}
    />
  );
});

function CollaborationPanel(props: {
  memoryKey: string;
  session: Session;
  childrenList: readonly CollabChild[];
  active?: boolean;
}) {
  const { memoryKey, session, childrenList: children } = props;
  const savedInitRef = useRef<CollabViewMemory | null | undefined>(undefined);
  if (savedInitRef.current === undefined) {
    savedInitRef.current = readCollabMemory(memoryKey);
  }
  const [open, setOpen] = useState(() => Boolean(savedInitRef.current?.open));
  const ctrl = useCollabListState(
    session,
    children,
    props.active ?? true,
    false,
    savedInitRef.current,
  );
  const panelRef = useRef<HTMLElement>(null);
  const scrollBodyRef = useRef<HTMLDivElement>(null);
  const scrollTopRef = useRef(savedInitRef.current?.scrollTop ?? 0);
  const restoredScrollRef = useRef(false);
  const snapshotRef = useRef<CollabViewMemory>({
    open,
    showHistory: ctrl.showHistory,
    openChild: ctrl.openChild,
    openTurnsByChild: ctrl.openTurnsByChild,
    scrollTop: scrollTopRef.current,
  });
  snapshotRef.current = {
    open,
    showHistory: ctrl.showHistory,
    openChild: ctrl.openChild,
    openTurnsByChild: ctrl.openTurnsByChild,
    scrollTop: scrollTopRef.current,
  };

  useLayoutEffect(() => {
    if (!open || restoredScrollRef.current) return;
    const el = scrollBodyRef.current;
    if (!el) return;
    restoredScrollRef.current = true;
    if (scrollTopRef.current > 0) el.scrollTop = scrollTopRef.current;
  }, [open]);

  useEffect(() => {
    writeCollabMemory(memoryKey, snapshotRef.current);
  }, [memoryKey, open, ctrl.showHistory, ctrl.openChild, ctrl.openTurnsByChild]);

  useLayoutEffect(
    () => () => {
      const top =
        snapshotRef.current.open && scrollBodyRef.current ? scrollBodyRef.current.scrollTop : 0;
      writeCollabMemory(memoryKey, { ...snapshotRef.current, scrollTop: top });
    },
    [memoryKey],
  );

  const stats = useMemo(
    () => summarizeCollab(ctrl.hasActiveBatch ? ctrl.active : children),
    [ctrl.hasActiveBatch, ctrl.active, children],
  );

  if (!session.archived && !open && isCollabAllSettledAndHandled(children)) {
    return null;
  }

  const primaryList = ctrl.hasActiveBatch ? ctrl.active : ctrl.history;
  const doneLabel =
    stats.done > 0
      ? stats.done < stats.total
        ? `完成 ${stats.done}/${stats.total}`
        : `已完成 ${stats.done}`
      : null;

  return (
    <section ref={panelRef} className={styles.panel} aria-label="协作会话">
      <div className={styles.head}>
        <button
          type="button"
          className={styles.summary}
          aria-expanded={open}
          onClick={(e) => {
            if (open) {
              anchorChatCollapse(e.currentTarget, panelRef.current);
              scrollTopRef.current = 0;
              restoredScrollRef.current = false;
            } else {
              releaseChatStick(e.currentTarget, panelRef.current);
            }
            setOpen((v) => !v);
          }}
        >
          <span className={styles.chev}>
            <Icon name={open ? "chevD" : "chevR"} size={13} />
          </span>
          <span className={styles.title}>协作</span>
          <span className={styles.counts}>
            {stats.waiting > 0 ? (
              <span className={styles.warn}>· 待处理 {stats.waiting}</span>
            ) : null}
            {stats.running > 0 ? (
              <span className={styles.active}>· 进行中 {stats.running}</span>
            ) : null}
            {stats.watching > 0 ? (
              <span className={styles.active}>· 后台任务 {stats.watching}</span>
            ) : null}
            {stats.preparing > 0 ? (
              <span className={styles.muted}>· 准备中 {stats.preparing}</span>
            ) : null}
            {stats.error > 0 ? <span className={styles.error}>· 出错 {stats.error}</span> : null}
            {stats.interrupted > 0 ? (
              <span className={styles.muted}>· 已中断 {stats.interrupted}</span>
            ) : null}
            {doneLabel ? <span className={styles.muted}>· {doneLabel}</span> : null}
            {ctrl.hasActiveBatch && ctrl.history.length > 0 ? (
              <span className={styles.muted}>· 历史 {ctrl.history.length}</span>
            ) : null}
          </span>
        </button>
      </div>

      {open ? (
        <div className={styles.drawer}>
          <div
            ref={scrollBodyRef}
            className={styles.scrollBody}
            onScroll={(e) => {
              scrollTopRef.current = e.currentTarget.scrollTop;
            }}
          >
            <CollabListBody ctrl={ctrl} primaryList={primaryList} />
          </div>
        </div>
      ) : null}
    </section>
  );
}

function CollabListBody(props: {
  ctrl: ReturnType<typeof useCollabListState>;
  primaryList: CollabChild[];
  emptyText?: string;
  carded?: boolean;
}) {
  const { ctrl, primaryList, carded } = props;
  const historyRef = useRef<HTMLDivElement>(null);
  const primaryContent =
    primaryList.length === 0 && props.emptyText ? (
      <div className={styles.emptyNote}>{props.emptyText}</div>
    ) : (
      ctrl.renderChildList(primaryList, "协作项列表")
    );
  const historyContent =
    ctrl.hasActiveBatch && ctrl.history.length > 0 ? (
      <div ref={historyRef} className={carded ? styles.paneCard : styles.historyBlock}>
        <button
          type="button"
          className={styles.historyToggle}
          aria-expanded={ctrl.showHistory}
          onClick={(e) => {
            if (ctrl.showHistory) anchorChatCollapse(e.currentTarget, historyRef.current);
            else releaseChatStick(e.currentTarget, historyRef.current);
            ctrl.setShowHistory((v) => !v);
          }}
        >
          <span className={styles.chev}>
            <Icon name={ctrl.showHistory ? "chevD" : "chevR"} size={12} />
          </span>
          <span>历史协作（{ctrl.history.length}）</span>
        </button>
        {ctrl.showHistory ? (
          <div className={styles.historyList}>
            {ctrl.renderChildList(ctrl.history, "历史协作列表")}
          </div>
        ) : null}
      </div>
    ) : null;

  return (
    <>
      {carded ? <div className={styles.paneCard}>{primaryContent}</div> : primaryContent}
      {historyContent}
    </>
  );
}

/** 工作区「协作」标签页与右侧家族栏：统一展示主会话与全部活跃/历史子会话，点击即直达完整对话。 */
export const CollaborationTab = memo(function CollaborationTab(props: {
  session: Session;
  activeSessionId?: string;
  active?: boolean;
  hideHead?: boolean;
  minimal?: boolean;
}) {
  const pageActive = props.active ?? true;
  const hubId = useMesh((s) => s.hubId);
  const liveSession = useSession(props.session.id);
  const session = liveSession ?? props.session;
  const memoryKey = `tab:${hubId ?? ""}:${session.id}`;
  return (
    <CollaborationTabInner
      key={memoryKey}
      memoryKey={memoryKey}
      session={session}
      activeSessionId={props.activeSessionId ?? session.id}
      pageActive={pageActive}
      hideHead={props.hideHead}
      minimal={props.minimal}
    />
  );
});

function CollaborationTabInner(props: {
  memoryKey: string;
  session: Session;
  activeSessionId: string;
  pageActive: boolean;
  hideHead?: boolean;
  minimal?: boolean;
}) {
  const { memoryKey, session, activeSessionId, pageActive } = props;
  const storedCollab = useMesh((s) => s.collabs[session.id]);
  const connected = useMesh((s) => s.connection.state === "connected");
  const metadataOnly = !(storedCollab && storedCollab.length > 0);
  const fallbackSessions = useMesh((s) => (metadataOnly ? s.sessions : EMPTY_SESSIONS));
  const savedInitRef = useRef<CollabViewMemory | null | undefined>(undefined);
  if (savedInitRef.current === undefined) {
    savedInitRef.current = readCollabMemory(memoryKey);
  }
  const paneBodyRef = useRef<HTMLDivElement>(null);
  const paneScrollTopRef = useRef(savedInitRef.current?.scrollTop ?? 0);

  // 冷启动直入子会话时若父会话尚未拉取协作快照，主动补拉一次以拿到实时轮次与后台任务计数。
  useEffect(() => {
    if (!pageActive || !connected || session.parent_id || storedCollab !== undefined) return;
    useMesh.setState((s) =>
      s.collabDirty[session.id] ? s : { collabDirty: { ...s.collabDirty, [session.id]: true } },
    );
    void refreshCollabIfDirty(session.id);
  }, [pageActive, connected, session.id, session.parent_id, storedCollab]);

  // 若协作快照尚未落盘但会话列表已有直属子会话，先以基础元数据兜底展示（按真实状态展示，不误标准备中）。
  const children = useMemo<readonly CollabChild[]>(() => {
    if (!metadataOnly) return storedCollab;
    const direct = fallbackSessions.filter((s) => s.parent_id === session.id);
    if (direct.length === 0) return EMPTY_COLLAB;
    return direct.map((s) => ({
      child_id: s.id,
      title: s.title,
      provider: s.provider,
      model: s.model,
      status: s.status,
      archived: s.archived,
      active_bg_tasks: 0,
      turns: [],
    }));
  }, [metadataOnly, storedCollab, fallbackSessions, session.id]);

  const ctrl = useCollabListState(
    session,
    children,
    pageActive,
    metadataOnly,
    savedInitRef.current,
    Boolean(props.minimal),
    activeSessionId,
  );
  const snapshotRef = useRef<CollabViewMemory>({
    open: true,
    showHistory: ctrl.showHistory,
    openChild: ctrl.openChild,
    openTurnsByChild: ctrl.openTurnsByChild,
    scrollTop: paneScrollTopRef.current,
  });
  snapshotRef.current = {
    open: true,
    showHistory: ctrl.showHistory,
    openChild: ctrl.openChild,
    openTurnsByChild: ctrl.openTurnsByChild,
    scrollTop: paneScrollTopRef.current,
  };

  useLayoutEffect(() => {
    const el = paneBodyRef.current;
    if (el && paneScrollTopRef.current > 0) el.scrollTop = paneScrollTopRef.current;
  }, []);

  useEffect(() => {
    writeCollabMemory(memoryKey, snapshotRef.current);
  }, [memoryKey, ctrl.showHistory, ctrl.openChild, ctrl.openTurnsByChild]);

  useLayoutEffect(
    () => () => {
      const top = paneBodyRef.current?.scrollTop ?? paneScrollTopRef.current;
      writeCollabMemory(memoryKey, { ...snapshotRef.current, scrollTop: top });
    },
    [memoryKey],
  );

  const primaryList = ctrl.hasActiveBatch ? ctrl.active : ctrl.history;
  const stats = useMemo(() => {
    if (!metadataOnly) return summarizeCollab(children);
    let done = 0;
    for (const child of children) {
      if (resolveChildState(child, true) === "done") done += 1;
    }
    return { done, total: children.length };
  }, [children, metadataOnly]);

  return (
    <div
      className={props.minimal ? `${styles.paneWrap} ${styles.paneMinimal}` : styles.paneWrap}
      aria-label="协作列表视图"
    >
      {!props.hideHead ? (
        <div className={styles.paneHead}>
          <span className={styles.paneTitle}>
            <span>协作</span>
            <span className={styles.ratio}>
              {stats.done > 0 ? `完成 ${stats.done}/${stats.total}` : `共 ${stats.total} 项`}
            </span>
          </span>
        </div>
      ) : null}
      <div
        ref={paneBodyRef}
        className={styles.paneBody}
        onScroll={(e) => {
          paneScrollTopRef.current = e.currentTarget.scrollTop;
        }}
      >
        <ParentFamilyRow
          session={session}
          current={activeSessionId === session.id}
          minimal={props.minimal}
          onSelect={selectSession}
        />
        <CollabListBody
          ctrl={ctrl}
          primaryList={primaryList}
          emptyText="暂无协作"
          carded={!props.minimal}
        />
      </div>
    </div>
  );
}
