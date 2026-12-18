// 主对话协作区：紧凑极简卡片，默认聚焦当前活跃批次并自动收纳已结清历史，支持单项与批量停止。

import { memo, useCallback, useEffect, useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { useKeyedLock, useSubmitLock } from "../../components/asyncHooks";
import { Button, IconButton, Tag } from "../../components/controls";
import type { CollabChild, CollabTurn, CollabTurnStatus } from "../../protocol";
import { interrupt, interruptAll, selectSession } from "../../state/actions";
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
import { compactDuration, modelLabel } from "../../state/format";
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

/** 仅当存在运行中/等待中/准备中子会话时每秒刷新一次时钟，空闲时零定时器开销。 */
function useLiveNow(active: boolean): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!active) return;
    setNow(Date.now());
    const id = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, [active]);
  return now;
}

/** 计算子会话展示耗时：活跃轮次显示实时运行时长，已结束显示末轮耗时。 */
function childElapsedLabel(child: CollabChild, state: ChildState, now: number): string | null {
  const lastTurn = child.turns.at(-1);
  if (!lastTurn) return null;
  if (state === "running" || state === "waiting" || state === "preparing") {
    const start = lastTurn.created_at;
    return start > 0 ? compactDuration(Math.max(0, now - start)) : null;
  }
  if (lastTurn.finished_at && lastTurn.finished_at >= lastTurn.created_at) {
    return compactDuration(lastTurn.finished_at - lastTurn.created_at);
  }
  return null;
}

/** 提取子会话单行进展摘要或错误信息（优先暴露错误）。 */
function childPreview(child: CollabChild): { text: string; isError: boolean } | null {
  const lastTurn = child.turns.at(-1);
  const err = lastTurn?.error?.trim();
  if (err) return { text: err, isError: true };
  const summary = lastTurn?.summary?.trim();
  if (summary) return { text: summary, isError: false };
  return null;
}

/** 协作列表交互态（主对话底部卡片与顶栏弹层共用）：脏快照刷新、展开态、停止锁与跳转。 */
function useCollabListState(
  session: Session,
  children: readonly CollabChild[],
  onAfterOpenChild?: () => void,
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
  const { busy: busyStop, run: runStopAll } = useSubmitLock();
  const { busyKeys: stoppingChild, run: runStopChild } = useKeyedLock();

  useEffect(() => {
    if (connected && dirty && !session.parent_id) void refreshCollabIfDirty(session.id);
  }, [connected, dirty, session.id, session.parent_id]);

  const { active, history } = useMemo(() => partitionCollabChildren(children), [children]);
  const sessionIds = useMemo(() => new Set(sessions.map((s) => s.id)), [sessions]);
  const hasActiveBatch = active.length > 0;
  const hasLiveChild = useMemo(
    () =>
      active.some((c) => {
        const st = childState(c);
        return st === "running" || st === "waiting" || st === "preparing";
      }),
    [active],
  );
  const liveNow = useLiveNow(hasLiveChild);
  const canStopAll = canInterruptAll(session, children);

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
  const handleStopAll = useCallback(
    () => runStopAll(() => interruptAll(session.id)),
    [runStopAll, session.id],
  );
  const handleOpenChild = useCallback(
    (childId: string) => {
      onAfterOpenChild?.();
      selectSession(childId);
    },
    [onAfterOpenChild],
  );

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
          stopping={stoppingChild.has(child.child_id)}
          canOpen={sessionIds.has(child.child_id)}
          liveNow={liveNow}
          onToggleChild={handleToggleChild}
          onToggleTurn={handleToggleTurn}
          onStopChild={handleStopChild}
          onOpenChild={handleOpenChild}
        />
      ))}
    </ul>
  );

  return {
    connected,
    active,
    history,
    hasActiveBatch,
    canStopAll,
    busyStop,
    showHistory,
    setShowHistory,
    handleStopAll,
    renderChildList,
  };
}

export const Collaboration = memo(function Collaboration({ session }: { session: Session }) {
  const children = useMesh((s) => s.collabs[session.id] ?? EMPTY_COLLAB);
  const [open, setOpen] = useState(false);
  const ctrl = useCollabListState(session, children);
  const stats = useMemo(
    () => summarizeCollab(ctrl.hasActiveBatch ? ctrl.active : children),
    [ctrl.hasActiveBatch, ctrl.active, children],
  );

  if (
    session.parent_id ||
    children.length === 0 ||
    (!session.archived && !open && isCollabAllSettledAndHandled(children))
  ) {
    return null;
  }

  const primaryList = ctrl.hasActiveBatch ? ctrl.active : ctrl.history;
  const busyHint =
    stats.running > 0 && stats.waiting > 0
      ? `${stats.running} 项运行中 · ${stats.waiting} 项待处理`
      : stats.waiting > 0
        ? `${stats.waiting} 项待处理`
        : `${stats.running} 项运行中`;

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
            {ctrl.hasActiveBatch && ctrl.history.length > 0 ? (
              <span className={styles.muted}>· 历史 {ctrl.history.length}</span>
            ) : null}
          </span>
        </button>
      </div>

      {open ? (
        <div className={styles.drawer}>
          {ctrl.canStopAll ? (
            <div className={styles.toolbar}>
              <span className={styles.toolbarHint}>{busyHint}</span>
              <button
                type="button"
                className={styles.stopAllBtn}
                disabled={!ctrl.connected || ctrl.busyStop}
                title="停止主会话及全部运行中的协作"
                onClick={ctrl.handleStopAll}
              >
                <Icon name="stop" size={11} />
                停止全部
              </button>
            </div>
          ) : null}

          <div className={styles.scrollBody}>
            {ctrl.renderChildList(primaryList, "协作项列表")}

            {ctrl.hasActiveBatch && ctrl.history.length > 0 ? (
              <div className={styles.historyBlock}>
                <button
                  type="button"
                  className={styles.historyToggle}
                  aria-expanded={ctrl.showHistory}
                  onClick={() => ctrl.setShowHistory((v) => !v)}
                >
                  <span className={styles.chev}>
                    <Icon name={ctrl.showHistory ? "chevD" : "chevR"} size={12} />
                  </span>
                  <span>历史协作（{ctrl.history.length}）</span>
                </button>
                {ctrl.showHistory ? ctrl.renderChildList(ctrl.history, "历史协作列表") : null}
              </div>
            ) : null}
          </div>
        </div>
      ) : null}
    </section>
  );
});

/** 顶栏常驻子会话弹层：始终可浏览当前主会话全部活跃与历史子会话，支持按轮回放与进入完整对话。 */
export const CollaborationPopover = memo(function CollaborationPopover(props: {
  session: Session;
  onClose?: () => void;
}) {
  const { session, onClose } = props;
  const storedCollab = useMesh((s) => s.collabs[session.id]);
  const sessions = useMesh((s) => s.sessions);

  // 若协作快照尚未落盘但会话列表已有直属子会话，先以基础元数据兜底展示避免空窗。
  const children = useMemo<readonly CollabChild[]>(() => {
    if (storedCollab && storedCollab.length > 0) return storedCollab;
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
  }, [storedCollab, sessions, session.id]);

  const ctrl = useCollabListState(session, children, onClose);
  const primaryList = ctrl.hasActiveBatch ? ctrl.active : ctrl.history;
  const stats = useMemo(() => summarizeCollab(children), [children]);

  return (
    <div className={styles.popoverWrap} aria-label="子会话弹层">
      <div className={styles.popoverHead}>
        <span className={styles.popoverTitle}>
          子会话
          <span className={styles.ratio}>
            {stats.done}/{stats.total}
          </span>
        </span>
        {ctrl.canStopAll ? (
          <button
            type="button"
            className={styles.stopAllBtn}
            disabled={!ctrl.connected || ctrl.busyStop}
            title="停止主会话及全部运行中的协作"
            onClick={ctrl.handleStopAll}
          >
            <Icon name="stop" size={11} />
            停止全部
          </button>
        ) : null}
      </div>
      <div className={styles.popoverBody}>
        {primaryList.length === 0 ? (
          <div className={styles.emptyNote}>暂无子会话</div>
        ) : (
          ctrl.renderChildList(primaryList, "子会话列表")
        )}
        {ctrl.hasActiveBatch && ctrl.history.length > 0 ? (
          <div className={styles.historyBlock}>
            <button
              type="button"
              className={styles.historyToggle}
              aria-expanded={ctrl.showHistory}
              onClick={() => ctrl.setShowHistory((v) => !v)}
            >
              <span className={styles.chev}>
                <Icon name={ctrl.showHistory ? "chevD" : "chevR"} size={12} />
              </span>
              <span>历史子会话（{ctrl.history.length}）</span>
            </button>
            {ctrl.showHistory ? ctrl.renderChildList(ctrl.history, "历史子会话列表") : null}
          </div>
        ) : null}
      </div>
    </div>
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
  canOpen: boolean;
  liveNow: number;
  onToggleChild: (childId: string) => void;
  onToggleTurn: (childId: string, turnId: string) => void;
  onStopChild: (childId: string) => void;
  onOpenChild: (childId: string) => void;
}) {
  const { child, parent } = props;
  const models = useModels(child.provider);
  const state = childState(child);
  const [badgeText, badgeCls] = STATE_VIEW[state];
  const modelText = modelLabel(models, child.model, null, false);
  const titleText = child.title || "未命名协作";
  const elapsed = childElapsedLabel(child, state, props.liveNow);
  const preview = childPreview(child);
  const canStop = canInterruptChild(parent, child);

  return (
    <li className={styles.item} data-collab-child={child.child_id} data-child-state={state}>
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
            {elapsed ? <span className={styles.elapsed}>{elapsed}</span> : null}
            <span className={`${styles.badge} ${styles[badgeCls]}`}>{badgeText}</span>
          </span>
          <span className={styles.childSub}>
            <span className={styles.model}>{modelText}</span>
            {child.turns.length > 0 ? (
              <span className={styles.roundsCount}>· {child.turns.length} 轮</span>
            ) : null}
            {child.archived ? <Tag>已归档</Tag> : null}
          </span>
          {preview ? (
            <span
              className={
                preview.isError
                  ? `${styles.childPreview} ${styles.childPreviewErr}`
                  : styles.childPreview
              }
              title={preview.text}
            >
              {preview.text}
            </span>
          ) : null}
        </button>
        {props.canOpen ? (
          <IconButton
            size="sm"
            className={styles.childActionBtn}
            aria-label="打开子会话完整对话"
            title="打开子会话完整对话"
            onClick={() => props.onOpenChild(child.child_id)}
          >
            <Icon name="external" size={12} />
          </IconButton>
        ) : null}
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
