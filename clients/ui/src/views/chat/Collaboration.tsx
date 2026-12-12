// 主对话内嵌协作卡片：一行总览完成数/总数，逐项按轮只读查看过程与结果，支持单独继续与明确停止全部。

import { memo, useCallback, useEffect, useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { ToolCard } from "../../components/ToolCard";
import { Button, Tag } from "../../components/controls";
import type { CollabChild, CollabTurn, CollabTurnStatus } from "../../protocol";
import { detachCollabChild, interruptAll } from "../../state/actions";
import {
  canInterruptAll,
  collabTurnKey,
  EMPTY_COLLAB,
  EMPTY_TURN_EVENTS,
  isCollabStale,
  latestCollabTurn,
  loadCollabTurnEvents,
  refreshCollabIfStale,
  summarizeCollab,
} from "../../state/collaboration";
import { errorLine } from "../../state/errors";
import { modelLabel, toolDuration, VENDOR_NAME } from "../../state/format";
import { handleMarkdownLink } from "../../state/linkRouter";
import { useModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { foldEvents } from "../../state/timeline";
import { assistantReplyText } from "../../state/timelineHelpers";
import type { ApprovalPart, Entry, Part, QuestionPart, Session } from "../../state/types";
import { writeClipboard } from "../../state/ui";
import styles from "./Collaboration.module.css";

const TURN_STATUS: Record<
  CollabTurnStatus,
  { label: string; cls: "active" | "ok" | "error" | "warn" }
> = {
  running: { label: "进行中", cls: "active" },
  done: { label: "已完成", cls: "ok" },
  error: { label: "出错", cls: "error" },
  interrupted: { label: "已中断", cls: "warn" },
};

function childBadge(child: CollabChild): {
  label: string;
  cls: "active" | "ok" | "error" | "warn";
} {
  const attached = !child.detached && !child.archived;
  if (attached && child.status === "waiting_approval") return { label: "待处理", cls: "warn" };
  if (attached && (child.status === "running" || child.turns.some((t) => t.status === "running"))) {
    return { label: "进行中", cls: "active" };
  }
  const last = latestCollabTurn(child.turns);
  if (child.status === "error" || last?.status === "error") return { label: "出错", cls: "error" };
  if (last?.status === "interrupted") return { label: "已中断", cls: "warn" };
  return { label: "已完成", cls: "ok" };
}

function decisionLabel(part: ApprovalPart): string {
  if (part.cancelled) return "已取消";
  if (part.decision === "allow") return "已允许";
  if (part.decision === "deny") return "已拒绝";
  return "待审批";
}

function questionLabel(part: QuestionPart): string {
  if (part.cancelled) return "已取消";
  if (part.answer !== null) return `已回答：${part.answer}`;
  return "待回答";
}

export const Collaboration = memo(function Collaboration(props: { session: Session }) {
  const { session } = props;
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const children = useMesh((s) => s.collabs[session.id] ?? EMPTY_COLLAB);
  const [open, setOpen] = useState(false);
  const [openChildren, setOpenChildren] = useState<Record<string, boolean>>({});
  const [openTurns, setOpenTurns] = useState<Record<string, boolean>>({});
  const [stoppingAll, setStoppingAll] = useState(false);
  const [detachingId, setDetachingId] = useState<string | null>(null);

  useEffect(() => {
    if (connected && !session.parent_id && isCollabStale(session.id)) {
      void refreshCollabIfStale(session.id);
    }
  }, [connected, session.id, session.parent_id]);

  const stats = useMemo(() => summarizeCollab(children), [children]);
  const showStopAll = canInterruptAll(session, children);

  const toggleChild = useCallback((childId: string) => {
    setOpenChildren((cur) => ({ ...cur, [childId]: !cur[childId] }));
  }, []);

  const toggleTurn = useCallback((turnUiKey: string) => {
    setOpenTurns((cur) => ({ ...cur, [turnUiKey]: !cur[turnUiKey] }));
  }, []);

  const onStopAll = useCallback(async () => {
    setStoppingAll(true);
    try {
      await interruptAll(session.id);
    } finally {
      setStoppingAll(false);
    }
  }, [session.id]);

  const onDetach = useCallback(
    async (childId: string) => {
      setDetachingId(childId);
      try {
        await detachCollabChild(session.id, childId);
      } finally {
        setDetachingId((cur) => (cur === childId ? null : cur));
      }
    },
    [session.id],
  );

  if (session.parent_id || children.length === 0) return null;

  return (
    <section className={styles.panel} aria-label="协作会话">
      <div className={styles.head}>
        <button
          type="button"
          className={styles.summary}
          aria-expanded={open}
          onClick={() => setOpen((v) => !v)}
        >
          <span className={styles.title}>
            <Icon name={open ? "chevD" : "chevR"} size={14} />
            协作会话
          </span>
          <span className={styles.counts}>
            <span>
              已完成 {stats.done}/{stats.total}
            </span>
            {stats.running > 0 ? (
              <span className={styles.active}>进行中 {stats.running}</span>
            ) : null}
            {stats.waiting > 0 ? <span className={styles.warn}>待处理 {stats.waiting}</span> : null}
            {stats.error > 0 ? <span className={styles.error}>出错 {stats.error}</span> : null}
            {stats.interrupted > 0 ? <span>已中断 {stats.interrupted}</span> : null}
            {stats.totalRounds > 0 ? (
              <span className={styles.meta}>共 {stats.totalRounds} 轮</span>
            ) : null}
          </span>
        </button>
        {showStopAll ? (
          <Button
            variant="danger"
            size="xs"
            className={styles.stopAll}
            disabled={!connected || stoppingAll}
            title="同时停止当前主会话和仍附着的协作会话"
            onClick={() => void onStopAll()}
          >
            <Icon name="stop" size={12} />
            停止全部
          </Button>
        ) : null}
      </div>

      {open ? (
        <ol className={styles.list} aria-label="协作项列表">
          {children.map((child) => (
            <CollabChildRow
              key={child.child_id}
              hubId={hubId}
              parentSession={session}
              child={child}
              open={Boolean(openChildren[child.child_id])}
              openTurns={openTurns}
              connected={connected}
              detaching={detachingId === child.child_id}
              onToggleChild={toggleChild}
              onToggleTurn={toggleTurn}
              onDetach={onDetach}
            />
          ))}
        </ol>
      ) : null}
    </section>
  );
});

const CollabChildRow = memo(function CollabChildRow(props: {
  hubId: string | null;
  parentSession: Session;
  child: CollabChild;
  open: boolean;
  openTurns: Record<string, boolean>;
  connected: boolean;
  detaching: boolean;
  onToggleChild: (childId: string) => void;
  onToggleTurn: (turnUiKey: string) => void;
  onDetach: (childId: string) => Promise<void>;
}) {
  const { child, parentSession } = props;
  const models = useModels(child.provider);
  const badge = childBadge(child);
  const canDetach = !parentSession.archived && !child.detached && !child.archived;
  const sortedTurns = useMemo(
    () => [...child.turns].sort((a, b) => a.round - b.round || a.created_at - b.created_at),
    [child.turns],
  );
  const modelText = modelLabel(models, child.model, null, false);

  return (
    <li className={styles.child} data-collab-child={child.child_id}>
      <div className={styles.childHead}>
        <button
          type="button"
          className={styles.childToggle}
          aria-expanded={props.open}
          onClick={() => props.onToggleChild(child.child_id)}
        >
          <Icon name={props.open ? "chevD" : "chevR"} size={14} />
          <VendorMark kind={child.provider} size="mark" />
          <span className={styles.childTitle}>{child.title || "未命名协作"}</span>
          <span className={styles.meta}>
            {VENDOR_NAME[child.provider]} · {modelText}
          </span>
          <span className={styles[badge.cls]}>{badge.label}</span>
          {child.detached ? <Tag>已独立</Tag> : null}
          {child.archived ? <Tag>已归档</Tag> : null}
          {sortedTurns.length > 0 ? (
            <span className={styles.meta}>{sortedTurns.length} 轮</span>
          ) : null}
        </button>
        {canDetach ? (
          <Button
            size="xs"
            className={styles.actionBtn}
            disabled={!props.connected || props.detaching}
            title="转为独立普通会话并切换查看"
            onClick={() => void props.onDetach(child.child_id)}
          >
            单独继续
          </Button>
        ) : null}
      </div>

      {props.open ? (
        sortedTurns.length === 0 ? (
          <div className={styles.empty}>
            {child.archived ? "历史协作记录（无分轮明细）" : "暂无分轮记录"}
          </div>
        ) : (
          <ol className={styles.rounds} aria-label={`${child.title || "协作"}轮次列表`}>
            {sortedTurns.map((turn) => {
              const turnUiKey = `${child.child_id}:${turn.turn_id}`;
              return (
                <CollabTurnRow
                  key={turn.turn_id}
                  hubId={props.hubId}
                  parentId={parentSession.id}
                  child={child}
                  turn={turn}
                  open={Boolean(props.openTurns[turnUiKey])}
                  connected={props.connected}
                  readOnlySnapshot={child.detached || child.archived || parentSession.archived}
                  onToggle={() => props.onToggleTurn(turnUiKey)}
                />
              );
            })}
          </ol>
        )
      ) : null}
    </li>
  );
});

const CollabTurnRow = memo(function CollabTurnRow(props: {
  hubId: string | null;
  parentId: string;
  child: CollabChild;
  turn: CollabTurn;
  open: boolean;
  connected: boolean;
  readOnlySnapshot: boolean;
  onToggle: () => void;
}) {
  const { hubId, parentId, child, turn } = props;
  const cacheKey = hubId ? collabTurnKey(hubId, parentId, child.child_id, turn.turn_id) : null;
  const turnState = useMesh((s) => (cacheKey ? s.collabTurnEvents[cacheKey] : undefined));
  const statusInfo = TURN_STATUS[turn.status];
  const preview = turn.summary?.trim() || turn.error?.trim() || "";

  useEffect(() => {
    if (!props.open || !props.connected || !hubId) return;
    if (!turnState?.loaded && !turnState?.loading && !turnState?.error) {
      void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id);
    }
  }, [
    props.open,
    props.connected,
    hubId,
    parentId,
    child.child_id,
    turn.turn_id,
    turn.status,
    turn.end_seq,
    turnState?.loaded,
    turnState?.loading,
    turnState?.error,
  ]);

  const events = turnState?.events ?? EMPTY_TURN_EVENTS;
  const folded = useMemo(() => foldEvents(events), [events]);
  const openLink = useCallback((url: string) => handleMarkdownLink(parentId, url), [parentId]);

  return (
    <li className={styles.turn}>
      <button
        type="button"
        className={styles.turnToggle}
        aria-expanded={props.open}
        onClick={props.onToggle}
      >
        <Icon name={props.open ? "chevD" : "chevR"} size={12} />
        <span className={styles.roundNo}>第 {turn.round} 轮</span>
        <span className={`${styles.turnMeta} ${styles[statusInfo.cls]}`}>{statusInfo.label}</span>
        {preview ? <span className={styles.preview}>{preview}</span> : null}
      </button>

      {props.open ? (
        <div className={styles.turnBody} data-collab-turn={turn.turn_id} data-readonly="true">
          {props.readOnlySnapshot ? (
            <div className={styles.snapshotNote}>
              只读快照{child.detached ? "（脱离后不再更新）" : ""}
            </div>
          ) : null}
          {turnState?.loading && events.length === 0 ? (
            <div className={styles.empty}>正在加载本轮过程…</div>
          ) : turnState?.error ? (
            <div className={styles.errorRow}>
              <span>加载失败：{turnState.error}</span>
              <Button
                size="xs"
                onClick={() =>
                  void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id, { force: true })
                }
              >
                重试
              </Button>
            </div>
          ) : folded.entries.length > 0 ? (
            folded.entries.map((entry) => (
              <ReadOnlyEntry key={entry.key} entry={entry} onOpenLink={openLink} />
            ))
          ) : turnState?.loaded ? (
            <div className={styles.empty}>{preview || "本轮暂无过程明细"}</div>
          ) : !props.connected ? (
            <div className={styles.empty}>{preview || "连接后可查看完整过程"}</div>
          ) : null}

          {turnState?.hasMore ? (
            <div className={styles.moreRow}>
              <Button
                size="xs"
                disabled={!props.connected || turnState.loading}
                onClick={() =>
                  void loadCollabTurnEvents(parentId, child.child_id, turn.turn_id, { more: true })
                }
              >
                {turnState.loading ? "加载中…" : "加载更多过程"}
              </Button>
            </div>
          ) : null}
        </div>
      ) : null}
    </li>
  );
});

function ReadOnlyEntry(props: { entry: Entry; onOpenLink: (url: string) => void }) {
  const { entry } = props;
  if (entry.kind === "user") {
    return <div className={styles.prompt}>{entry.text}</div>;
  }
  if (entry.kind === "error") {
    return <div className={styles.error}>{errorLine(entry.error)}</div>;
  }
  if (entry.kind === "note") {
    return <div className={styles.meta}>{entry.text}</div>;
  }
  return (
    <>
      {entry.parts.map((part) => (
        <ReadOnlyPart key={part.id} part={part} onOpenLink={props.onOpenLink} />
      ))}
      {entry.error ? <div className={styles.error}>{errorLine(entry.error)}</div> : null}
    </>
  );
}

function ReadOnlyPart(props: { part: Part; onOpenLink: (url: string) => void }) {
  const { part } = props;
  switch (part.kind) {
    case "steer":
      return <div className={styles.prompt}>补充：{part.text}</div>;
    case "think":
      return (
        <details className={styles.think}>
          <summary className={styles.thinkSummary}>
            思考过程 · 约 {part.text.replace(/\s/g, "").length} 字
          </summary>
          <div className={styles.thinkText}>{part.text}</div>
        </details>
      );
    case "text": {
      const text = assistantReplyText(part.text, false);
      return text ? (
        <Markdown text={text} onOpenLink={props.onOpenLink} onCopy={writeClipboard} />
      ) : null;
    }
    case "tool":
      return (
        <ToolCard
          name={part.name}
          input={part.input}
          output={part.output}
          ok={part.ok}
          duration={part.durationMs === null ? null : toolDuration(part.durationMs)}
        />
      );
    case "approval":
      return (
        <div className={styles.decisionRow}>
          <span>工具审批：{part.tool || part.command}</span>
          <span className={styles.meta}>{decisionLabel(part)}</span>
        </div>
      );
    case "question":
      return (
        <div className={styles.decisionRow}>
          <span>提问：{part.prompt}</span>
          <span className={styles.meta}>{questionLabel(part)}</span>
        </div>
      );
  }
}
