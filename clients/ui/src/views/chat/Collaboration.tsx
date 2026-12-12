// 主对话协作区：一行折叠汇总完成数/总数，展开按轮只读查看过程，支持单独继续与明确停止全部。

import { useEffect, useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { ToolCard } from "../../components/ToolCard";
import { Button, Tag } from "../../components/controls";
import type { CollabChild, CollabTurn, CollabTurnStatus } from "../../protocol";
import { detachCollabChild, interruptAll } from "../../state/actions";
import {
  canInterruptAll,
  childState,
  collabTurnKey,
  EMPTY_COLLAB,
  EMPTY_TURN_EVENTS,
  loadCollabTurnEvents,
  refreshCollabIfDirty,
  summarizeCollab,
  type ChildState,
} from "../../state/collaboration";
import { errorLine } from "../../state/errors";
import { modelLabel, toolDuration, VENDOR_NAME } from "../../state/format";
import { handleMarkdownLink } from "../../state/linkRouter";
import { useModels } from "../../state/selectors";
import { useMesh } from "../../state/store";
import { foldEvents } from "../../state/timeline";
import { assistantReplyText } from "../../state/timelineHelpers";
import type { Entry, Part, Session } from "../../state/types";
import { writeClipboard } from "../../state/ui";
import styles from "./Collaboration.module.css";

const STATE_VIEW: Record<
  ChildState | CollabTurnStatus,
  [string, "active" | "ok" | "error" | "warn"]
> = {
  running: ["进行中", "active"],
  waiting: ["待处理", "warn"],
  done: ["已完成", "ok"],
  error: ["出错", "error"],
  interrupted: ["已中断", "warn"],
};

export function Collaboration({ session }: { session: Session }) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const dirty = useMesh((s) => Boolean(s.collabDirty[session.id]));
  const children = useMesh((s) => s.collabs[session.id] ?? EMPTY_COLLAB);
  const [open, setOpen] = useState(false);
  const [openChild, setOpenChild] = useState<Record<string, boolean>>({});
  const [openTurn, setOpenTurn] = useState<Record<string, boolean>>({});
  const [busyStop, setBusyStop] = useState(false);
  const [detaching, setDetaching] = useState<string | null>(null);

  useEffect(() => {
    if (connected && dirty && !session.parent_id) void refreshCollabIfDirty(session.id);
  }, [connected, dirty, session.id, session.parent_id]);

  const stats = useMemo(() => summarizeCollab(children), [children]);
  if (session.parent_id || children.length === 0) return null;

  return (
    <section className={styles.panel} aria-label="协作会话">
      <div className={styles.row}>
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
            {stats.totalRounds > 0 ? <span>共 {stats.totalRounds} 轮</span> : null}
          </span>
        </button>
        {canInterruptAll(session, children) ? (
          <Button
            variant="danger"
            size="xs"
            className={styles.btn}
            disabled={!connected || busyStop}
            title="同时停止主会话与全部仍附着的协作会话"
            onClick={() => {
              setBusyStop(true);
              void interruptAll(session.id).finally(() => setBusyStop(false));
            }}
          >
            <Icon name="stop" size={12} />
            停止全部
          </Button>
        ) : null}
      </div>

      {open ? (
        <ol className={styles.list} aria-label="协作项列表">
          {children.map((child) => (
            <ChildRow
              key={child.child_id}
              hubId={hubId}
              parent={session}
              child={child}
              open={Boolean(openChild[child.child_id])}
              openTurn={openTurn}
              connected={connected}
              detaching={detaching === child.child_id}
              onToggle={() => setOpenChild((m) => ({ ...m, [child.child_id]: !m[child.child_id] }))}
              onToggleTurn={(k) => setOpenTurn((m) => ({ ...m, [k]: !m[k] }))}
              onDetach={() => {
                setDetaching(child.child_id);
                void detachCollabChild(session.id, child.child_id).finally(() =>
                  setDetaching((cur) => (cur === child.child_id ? null : cur)),
                );
              }}
            />
          ))}
        </ol>
      ) : null}
    </section>
  );
}

function ChildRow(props: {
  hubId: string | null;
  parent: Session;
  child: CollabChild;
  open: boolean;
  openTurn: Record<string, boolean>;
  connected: boolean;
  detaching: boolean;
  onToggle: () => void;
  onToggleTurn: (turnKey: string) => void;
  onDetach: () => void;
}) {
  const { child, parent } = props;
  const models = useModels(child.provider);
  const [badgeText, badgeCls] = STATE_VIEW[childState(child)];
  const canDetach = !parent.archived && !child.detached && !child.archived;
  return (
    <li className={styles.item} data-collab-child={child.child_id}>
      <div className={styles.row}>
        <button
          type="button"
          className={styles.toggle}
          aria-expanded={props.open}
          onClick={props.onToggle}
        >
          <Icon name={props.open ? "chevD" : "chevR"} size={14} />
          <VendorMark kind={child.provider} size="mark" />
          <span className={styles.name}>{child.title || "未命名协作"}</span>
          <span className={styles.meta}>
            {VENDOR_NAME[child.provider]} · {modelLabel(models, child.model, null, false)}
          </span>
          <span className={styles[badgeCls]}>{badgeText}</span>
          {child.detached ? <Tag>已独立</Tag> : null}
          {child.archived ? <Tag>已归档</Tag> : null}
          {child.turns.length > 0 ? (
            <span className={styles.meta}>{child.turns.length} 轮</span>
          ) : null}
        </button>
        {canDetach ? (
          <Button
            size="xs"
            className={styles.btn}
            disabled={!props.connected || props.detaching}
            onClick={props.onDetach}
          >
            单独继续
          </Button>
        ) : null}
      </div>

      {props.open ? (
        child.turns.length === 0 ? (
          <div className={styles.note}>
            {child.archived ? "历史协作记录（无分轮明细）" : "暂无分轮记录"}
          </div>
        ) : (
          <ol className={styles.rounds} aria-label={`${child.title || "协作"}轮次列表`}>
            {child.turns.map((turn) => {
              const uiKey = `${child.child_id}:${turn.turn_id}`;
              return (
                <TurnRow
                  key={turn.turn_id}
                  hubId={props.hubId}
                  parentId={parent.id}
                  child={child}
                  turn={turn}
                  open={Boolean(props.openTurn[uiKey])}
                  connected={props.connected}
                  snapshot={child.detached || child.archived || parent.archived}
                  onToggle={() => props.onToggleTurn(uiKey)}
                />
              );
            })}
          </ol>
        )
      ) : null}
    </li>
  );
}

function TurnRow(props: {
  hubId: string | null;
  parentId: string;
  child: CollabChild;
  turn: CollabTurn;
  open: boolean;
  connected: boolean;
  snapshot: boolean;
  onToggle: () => void;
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
  const folded = useMemo(() => foldEvents(events), [events]);

  return (
    <li className={styles.turn}>
      <button
        type="button"
        className={styles.turnToggle}
        aria-expanded={props.open}
        onClick={props.onToggle}
      >
        <Icon name={props.open ? "chevD" : "chevR"} size={12} />
        <span className={styles.name}>第 {turn.round} 轮</span>
        <span className={styles[statusCls]}>{statusText}</span>
        {preview ? <span className={styles.preview}>{preview}</span> : null}
      </button>

      {props.open ? (
        <div className={styles.body} data-collab-turn={turn.turn_id} data-readonly="true">
          {props.snapshot ? (
            <div className={styles.note}>只读快照{child.detached ? "（脱离后不再更新）" : ""}</div>
          ) : null}
          {state?.loading && events.length === 0 ? (
            <div className={styles.note}>正在加载本轮过程…</div>
          ) : state?.error ? (
            <div className={styles.row}>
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
          ) : folded.entries.length > 0 ? (
            folded.entries.map((entry) => (
              <ReadOnlyEntry key={entry.key} parentId={parentId} entry={entry} />
            ))
          ) : (
            <div className={styles.note}>
              {preview || (state?.loaded ? "本轮暂无过程明细" : "连接后可查看完整过程")}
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
}

function ReadOnlyEntry({ parentId, entry }: { parentId: string; entry: Entry }) {
  if (entry.kind === "user") return <div className={styles.prompt}>{entry.text}</div>;
  if (entry.kind === "error") return <div className={styles.error}>{errorLine(entry.error)}</div>;
  if (entry.kind === "note") return <div className={styles.note}>{entry.text}</div>;
  return (
    <>
      {entry.parts.map((part) => (
        <ReadOnlyPart key={part.id} parentId={parentId} part={part} />
      ))}
      {entry.error ? <div className={styles.error}>{errorLine(entry.error)}</div> : null}
    </>
  );
}

function ReadOnlyPart({ parentId, part }: { parentId: string; part: Part }) {
  if (part.kind === "steer") return <div className={styles.prompt}>补充：{part.text}</div>;
  if (part.kind === "think") {
    return (
      <details className={styles.note}>
        <summary>思考过程</summary>
        <div>{part.text}</div>
      </details>
    );
  }
  if (part.kind === "text") {
    const text = assistantReplyText(part.text, false);
    return text ? (
      <Markdown
        text={text}
        onOpenLink={(url) => handleMarkdownLink(parentId, url)}
        onCopy={writeClipboard}
      />
    ) : null;
  }
  if (part.kind === "tool") {
    return (
      <ToolCard
        name={part.name}
        input={part.input}
        output={part.output}
        ok={part.ok}
        duration={part.durationMs === null ? null : toolDuration(part.durationMs)}
      />
    );
  }
  if (part.kind === "approval") {
    const label = part.cancelled
      ? "已取消"
      : part.decision === "allow"
        ? "已允许"
        : part.decision === "deny"
          ? "已拒绝"
          : "待审批";
    return (
      <div className={styles.note}>
        工具审批：{part.tool || part.command}（{label}）
      </div>
    );
  }
  const label = part.cancelled
    ? "已取消"
    : part.answer !== null
      ? `已回答：${part.answer}`
      : "待回答";
  return (
    <div className={styles.note}>
      提问：{part.prompt}（{label}）
    </div>
  );
}
