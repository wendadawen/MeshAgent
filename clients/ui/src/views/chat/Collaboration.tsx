// 主对话协作区与工作区协作页：默认聚焦当前活跃批次并自动收纳已结清历史，支持单项停止与跳转。

import { memo, useCallback, useEffect, useMemo, useState } from "react";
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
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { ChildRow, resolveChildState } from "./CollabRows";
import { releaseChatStick } from "./chatScrollInput";
import styles from "./Collaboration.module.css";

const EMPTY_OPEN_TURNS: Readonly<Record<string, boolean>> = {};

/** 协作列表交互态（主对话底部卡片与工作区协作页共用）：脏快照刷新、展开态、停止锁与跳转。 */
function useCollabListState(
  session: Session,
  children: readonly CollabChild[],
  pageActive = true,
  metadataOnly = false,
) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const dirty = useMesh((s) => Boolean(s.collabDirty[session.id]));
  const sessions = useMesh((s) => s.sessions);
  const [showHistory, setShowHistory] = useState(false);
  const [openChild, setOpenChild] = useState<Record<string, boolean>>({});
  const [openTurnsByChild, setOpenTurnsByChild] = useState<Record<string, Record<string, boolean>>>(
    {},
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
      if (st === "done") hist.push(child);
      else act.push(child);
    }
    return { active: act, history: hist };
  }, [children, metadataOnly]);
  const sessionIds = useMemo(() => new Set(sessions.map((s) => s.id)), [sessions]);
  const hasActiveBatch = active.length > 0;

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
    showHistory,
    setShowHistory,
    renderChildList,
  };
}

export const Collaboration = memo(function Collaboration(props: {
  session: Session;
  active?: boolean;
}) {
  const { session } = props;
  const children = useMesh((s) =>
    session.parent_id ? EMPTY_COLLAB : (s.collabs[session.id] ?? EMPTY_COLLAB),
  );
  if (session.parent_id || children.length === 0) {
    return null;
  }
  return <CollaborationPanel session={session} childrenList={children} active={props.active} />;
});

function CollaborationPanel(props: {
  session: Session;
  childrenList: readonly CollabChild[];
  active?: boolean;
}) {
  const { session, childrenList: children } = props;
  const [open, setOpen] = useState(false);
  const ctrl = useCollabListState(session, children, props.active ?? true);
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
    <section className={styles.panel} aria-label="协作会话">
      <div className={styles.head}>
        <button
          type="button"
          className={styles.summary}
          aria-expanded={open}
          onClick={(e) => {
            if (!open) releaseChatStick(e.currentTarget);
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
          <div className={styles.scrollBody}>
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
  const primaryContent =
    primaryList.length === 0 && props.emptyText ? (
      <div className={styles.emptyNote}>{props.emptyText}</div>
    ) : (
      ctrl.renderChildList(primaryList, "协作项列表")
    );
  const historyContent =
    ctrl.hasActiveBatch && ctrl.history.length > 0 ? (
      <div className={carded ? styles.paneCard : styles.historyBlock}>
        <button
          type="button"
          className={styles.historyToggle}
          aria-expanded={ctrl.showHistory}
          onClick={(e) => {
            if (!ctrl.showHistory) releaseChatStick(e.currentTarget);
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

/** 工作区「协作」标签页：完整纵向浏览当前主会话全部活跃与历史子会话，支持按轮回放、停止与跳转完整对话。 */
export const CollaborationTab = memo(function CollaborationTab(props: {
  session: Session;
  active?: boolean;
}) {
  const pageActive = props.active ?? true;
  const liveSession = useSession(props.session.id);
  const session = liveSession ?? props.session;
  const storedCollab = useMesh((s) => s.collabs[session.id]);
  const sessions = useMesh((s) => s.sessions);
  const metadataOnly = !(storedCollab && storedCollab.length > 0);

  // 若协作快照尚未落盘但会话列表已有直属子会话，先以基础元数据兜底展示（按真实状态展示，不误标准备中）。
  const children = useMemo<readonly CollabChild[]>(() => {
    if (!metadataOnly) return storedCollab;
    const direct = sessions.filter((s) => s.parent_id === session.id);
    if (direct.length === 0) return EMPTY_COLLAB;
    return direct.map((s) => ({
      child_id: s.id,
      title: s.title,
      provider: s.provider,
      model: s.model,
      status: s.status,
      archived: s.archived,
      turns: [],
    }));
  }, [metadataOnly, storedCollab, sessions, session.id]);

  const ctrl = useCollabListState(session, children, pageActive, metadataOnly);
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
    <div className={styles.paneWrap} aria-label="协作列表视图">
      <div className={styles.paneHead}>
        <span className={styles.paneTitle}>
          <span>协作</span>
          <span className={styles.ratio}>
            {stats.done > 0 ? `完成 ${stats.done}/${stats.total}` : `共 ${stats.total} 项`}
          </span>
        </span>
      </div>
      <div className={styles.paneBody}>
        <CollabListBody ctrl={ctrl} primaryList={primaryList} emptyText="暂无协作" carded />
      </div>
    </div>
  );
});
