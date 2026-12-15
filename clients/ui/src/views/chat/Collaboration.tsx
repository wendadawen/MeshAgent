// 主对话协作区：紧凑极简卡片，默认聚焦当前活跃批次并自动收纳已结清历史，支持单项与批量停止。

import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import type { CollabChild, CollabTurn, CollabTurnStatus } from "../../protocol";
import { interrupt, interruptAll } from "../../state/actions";
import {
  canInterruptAll,
  canInterruptChild,
  childState,
  collabTurnKey,
  EMPTY_COLLAB,
  EMPTY_TURN_EVENTS,
  isCollabAllSettledAndHandled,
  loadCollabTurnEvents,
  partitionCollabChildren,
  refreshCollabIfDirty,
  summarizeCollab,
  type ChildState,
} from "../../state/collaboration";
import { modelLabel } from "../../state/format";
import { useModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { foldEvents } from "../../state/timeline";
import type { Session } from "../../state/types";
import { ReadOnlyEntry } from "./CollabTurnBody";
import styles from "./Collaboration.module.css";

const STATE_VIEW: Record<
  ChildState | CollabTurnStatus,
  [string, "active" | "ok" | "error" | "warn"]
> = {
  preparing: ["准备中", "active"],
  running: ["进行中", "active"],
  waiting: ["待处理", "warn"],
  done: ["已完成", "ok"],
  error: ["出错", "error"],
  interrupted: ["已中断", "warn"],
};

const EMPTY_OPEN_TURNS: Readonly<Record<string, boolean>> = {};

export const Collaboration = memo(function Collaboration({ session }: { session: Session }) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const dirty = useMesh((s) => Boolean(s.collabDirty[session.id]));
  const children = useMesh((s) => s.collabs[session.id] ?? EMPTY_COLLAB);
  const [open, setOpen] = useState(false);
  const [showHistory, setShowHistory] = useState(false);
  const [openChild, setOpenChild] = useState<Record<string, boolean>>({});
  const [openTurnsByChild, setOpenTurnsByChild] = useState<Record<string, Record<string, boolean>>>(
    {},
  );
  const [busyStop, setBusyStop] = useState(false);
  const [stoppingChild, setStoppingChild] = useState<Record<string, boolean>>({});
  const busyStopRef = useRef(false);
  const stoppingChildRef = useRef<Set<string>>(new Set());
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (connected && dirty && !session.parent_id) void refreshCollabIfDirty(session.id);
  }, [connected, dirty, session.id, session.parent_id]);

  const { active, history } = useMemo(() => partitionCollabChildren(children), [children]);
  const hasActiveBatch = active.length > 0;
  const stats = useMemo(
    () => summarizeCollab(hasActiveBatch ? active : children),
    [hasActiveBatch, active, children],
  );
  const canStopAll = canInterruptAll(session, children);

  const handleToggleChild = useCallback((childId: string) => {
    setOpenChild((m) => ({ ...m, [childId]: !m[childId] }));
  }, []);

  const handleToggleTurn = useCallback((childId: string, turnId: string) => {
    setOpenTurnsByChild((prev) => {
      const childMap = prev[childId];
      return {
        ...prev,
        [childId]: { ...childMap, [turnId]: !childMap?.[turnId] },
      };
    });
  }, []);

  const handleStopChild = useCallback((childId: string) => {
    if (stoppingChildRef.current.has(childId)) return;
    stoppingChildRef.current.add(childId);
    setStoppingChild((m) => (m[childId] ? m : { ...m, [childId]: true }));
    void interrupt(childId).finally(() => {
      stoppingChildRef.current.delete(childId);
      if (!mountedRef.current) return;
      setStoppingChild((m) => {
        if (!m[childId]) return m;
        const { [childId]: _removed, ...rest } = m;
        return rest;
      });
    });
  }, []);

  const handleStopAll = useCallback(() => {
    if (busyStopRef.current) return;
    busyStopRef.current = true;
    setBusyStop(true);
    void interruptAll(session.id).finally(() => {
      busyStopRef.current = false;
      if (mountedRef.current) setBusyStop(false);
    });
  }, [session.id]);

  if (
    session.parent_id ||
    children.length === 0 ||
    (!session.archived && !open && isCollabAllSettledAndHandled(children))
  ) {
    return null;
  }

  const primaryList = hasActiveBatch ? active : history;
  const busyHint =
    stats.running > 0 && stats.waiting > 0
      ? `${stats.running} 项运行中 · ${stats.waiting} 项待处理`
      : stats.waiting > 0
        ? `${stats.waiting} 项待处理`
        : `${stats.running} 项运行中`;

  const renderChildList = (list: CollabChild[], label: string) => (
    <ul className={styles.list} aria-label={label}>
      {list.map((child) => (
        <ChildRow
          key={child.child_id}
          hubId={hubId}
          parent={session}
          child={child}
          open={Boolean(openChild[child.child_id])}
          openTurns={openTurnsByChild[child.child_id] ?? EMPTY_OPEN_TURNS}
          connected={connected}
          stopping={Boolean(stoppingChild[child.child_id])}
          onToggleChild={handleToggleChild}
          onToggleTurn={handleToggleTurn}
          onStopChild={handleStopChild}
        />
      ))}
    </ul>
  );

  return (
    <section className={styles.panel} aria-label="协作会话">
      <div className={styles.head}>
        <button
          type="button"
          className={styles.summary}
          aria-expanded={open}
          onClick={() => setOpen((v) => !v)}
        >
          <span className={styles.chev}>
            <Icon name={open ? "chevD" : "chevR"} size={13} />
          </span>
          <span className={styles.title}>协作</span>
          <span className={styles.ratio}>
            {stats.done}/{stats.total}
          </span>
          <span className={styles.counts}>
            {stats.waiting > 0 ? (
              <span className={styles.warn}>· 待处理 {stats.waiting}</span>
            ) : null}
            {stats.preparing > 0 ? (
              <span className={styles.muted}>· 准备中 {stats.preparing}</span>
            ) : null}
            {stats.running > 0 ? (
              <span className={styles.active}>· 进行中 {stats.running}</span>
            ) : null}
            {stats.error > 0 ? <span className={styles.error}>· 出错 {stats.error}</span> : null}
            {stats.interrupted > 0 ? (
              <span className={styles.muted}>· 已中断 {stats.interrupted}</span>
            ) : null}
            {hasActiveBatch && history.length > 0 ? (
              <span className={styles.muted}>· 历史 {history.length}</span>
            ) : null}
          </span>
        </button>
      </div>

      {open ? (
        <div className={styles.drawer}>
          {canStopAll ? (
            <div className={styles.toolbar}>
              <span className={styles.toolbarHint}>{busyHint}</span>
              <button
                type="button"
                className={styles.stopAllBtn}
                disabled={!connected || busyStop}
                title="停止主会话及全部运行中的协作"
                onClick={handleStopAll}
              >
                <Icon name="stop" size={11} />
                停止全部
              </button>
            </div>
          ) : null}

          <div className={styles.scrollBody}>
            {renderChildList(primaryList, "协作项列表")}

            {hasActiveBatch && history.length > 0 ? (
              <div className={styles.historyBlock}>
                <button
                  type="button"
                  className={styles.historyToggle}
                  aria-expanded={showHistory}
                  onClick={() => setShowHistory((v) => !v)}
                >
                  <span className={styles.chev}>
                    <Icon name={showHistory ? "chevD" : "chevR"} size={12} />
                  </span>
                  <span>历史协作（{history.length}）</span>
                </button>
                {showHistory ? renderChildList(history, "历史协作列表") : null}
              </div>
            ) : null}
          </div>
        </div>
      ) : null}
    </section>
  );
});

const ChildRow = memo(function ChildRow(props: {
  hubId: string | null;
  parent: Session;
  child: CollabChild;
  open: boolean;
  openTurns: Readonly<Record<string, boolean>>;
  connected: boolean;
  stopping: boolean;
  onToggleChild: (childId: string) => void;
  onToggleTurn: (childId: string, turnId: string) => void;
  onStopChild: (childId: string) => void;
}) {
  const { child, parent } = props;
  const models = useModels(child.provider);
  const [badgeText, badgeCls] = STATE_VIEW[childState(child)];
  const modelText = modelLabel(models, child.model, null, false);
  const titleText = child.title || "未命名协作";
  const canStop = canInterruptChild(parent, child);

  return (
    <li className={styles.item} data-collab-child={child.child_id}>
      <div className={styles.childRowHead}>
        <button
          type="button"
          className={styles.childBtn}
          aria-expanded={props.open}
          onClick={() => props.onToggleChild(child.child_id)}
        >
          <span className={styles.childTop}>
            <span className={styles.chev}>
              <Icon name={props.open ? "chevD" : "chevR"} size={12} />
            </span>
            <VendorMark kind={child.provider} size="mark" />
            <span className={styles.name}>{titleText}</span>
            <span className={`${styles.badge} ${styles[badgeCls]}`}>{badgeText}</span>
          </span>
          <span className={styles.childSub}>
            <span className={styles.model}>{modelText}</span>
            {child.turns.length > 0 ? (
              <span className={styles.roundsCount}>· {child.turns.length} 轮</span>
            ) : null}
            {child.archived ? <Tag>已归档</Tag> : null}
          </span>
        </button>
        {canStop ? (
          <IconButton
            size="sm"
            className={styles.childStopBtn}
            disabled={!props.connected || props.stopping}
            aria-label={`停止 ${titleText}`}
            title="停止此协作项"
            onClick={() => props.onStopChild(child.child_id)}
          >
            <Icon name="stop" size={11} />
          </IconButton>
        ) : null}
      </div>

      {props.open ? (
        child.turns.length === 0 ? (
          <div className={styles.emptyNote}>暂无分轮记录</div>
        ) : (
          <ul className={styles.rounds} aria-label={`${child.title || "协作"}轮次列表`}>
            {child.turns.map((turn) => (
              <TurnRow
                key={turn.turn_id}
                hubId={props.hubId}
                parentId={parent.id}
                child={child}
                turn={turn}
                open={Boolean(props.openTurns[turn.turn_id])}
                connected={props.connected}
                snapshot={child.archived || parent.archived}
                onToggleTurn={props.onToggleTurn}
              />
            ))}
          </ul>
        )
      ) : null}
    </li>
  );
});

const TurnRow = memo(function TurnRow(props: {
  hubId: string | null;
  parentId: string;
  child: CollabChild;
  turn: CollabTurn;
  open: boolean;
  connected: boolean;
  snapshot: boolean;
  onToggleTurn: (childId: string, turnId: string) => void;
}) {
  const { hubId, parentId, child, turn } = props;
  const key = hubId ? collabTurnKey(hubId, parentId, child.child_id, turn.turn_id) : null;
  const state = useMesh((s) => (key ? s.collabTurnEvents[key] : undefined));
  const [statusText, statusCls] = STATE_VIEW[turn.status];
  const preview = turn.summary?.trim() || turn.error?.trim() || "";

  useEffect(() => {
    if (
      props.open &&
      props.connected &&
      hubId &&
      !state?.loaded &&
      !state?.loading &&
      !state?.error
    ) {
      void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id);
    }
  }, [
    props.open,
    props.connected,
    hubId,
    parentId,
    child.child_id,
    turn.turn_id,
    state?.loaded,
    state?.loading,
    state?.error,
  ]);

  const events = state?.events ?? EMPTY_TURN_EVENTS;
  const folded = useMemo(() => (props.open ? foldEvents(events) : null), [props.open, events]);

  return (
    <li className={styles.turn}>
      <button
        type="button"
        className={styles.turnToggle}
        aria-expanded={props.open}
        onClick={() => props.onToggleTurn(child.child_id, turn.turn_id)}
      >
        <span className={styles.chev}>
          <Icon name={props.open ? "chevD" : "chevR"} size={11} />
        </span>
        <span className={styles.turnTitle}>第 {turn.round} 轮</span>
        <span className={`${styles.badge} ${styles[statusCls]}`}>{statusText}</span>
        {preview ? <span className={styles.preview}>{preview}</span> : null}
      </button>

      {props.open ? (
        <div className={styles.body} data-collab-turn={turn.turn_id} data-readonly="true">
          {props.snapshot ? <div className={styles.note}>只读快照</div> : null}
          {state?.loading && events.length === 0 ? (
            <div className={styles.note}>加载中…</div>
          ) : state?.error ? (
            <div className={styles.errRow}>
              <span className={styles.error}>加载失败：{state.error}</span>
              <Button
                size="xs"
                onClick={() =>
                  void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id, { force: true })
                }
              >
                重试
              </Button>
            </div>
          ) : folded && folded.entries.length > 0 ? (
            folded.entries.map((entry) => (
              <ReadOnlyEntry key={entry.key} parentId={parentId} entry={entry} />
            ))
          ) : (
            <div className={styles.note}>
              {preview || (state?.loaded ? "暂无明细" : "连接后查看")}
            </div>
          )}
          {state?.hasMore ? (
            <div>
              <Button
                size="xs"
                disabled={!props.connected || state.loading}
                onClick={() =>
                  void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id, { more: true })
                }
              >
                {state.loading ? "加载中…" : "加载更多过程"}
              </Button>
            </div>
          ) : null}
        </div>
      ) : null}
    </li>
  );
});
