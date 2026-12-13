// 主对话协作区：紧凑极简卡片，单行汇总状态、展开平铺各项与各轮只读过程，支持明确停止全部。

import { memo, useCallback, useEffect, useMemo, useState } from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { ToolCard } from "../../components/ToolCard";
import { Button, Tag } from "../../components/controls";
import type { CollabChild, CollabTurn, CollabTurnStatus } from "../../protocol";
import { interruptAll } from "../../state/actions";
import {
  canInterruptAll,
  childState,
  collabTurnKey,
  EMPTY_COLLAB,
  EMPTY_TURN_EVENTS,
  isCollabAllSettledAndHandled,
  loadCollabTurnEvents,
  refreshCollabIfDirty,
  summarizeCollab,
  type ChildState,
} from "../../state/collaboration";
import { errorLine } from "../../state/errors";
import { modelLabel, toolDuration } from "../../state/format";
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

  useEffect(() => {
    if (connected && dirty && !session.parent_id) void refreshCollabIfDirty(session.id);
  }, [connected, dirty, session.id, session.parent_id]);

  const stats = useMemo(() => summarizeCollab(children), [children]);
  if (
    session.parent_id ||
    children.length === 0 ||
    (!session.archived && !open && isCollabAllSettledAndHandled(children))
  ) {
    return null;
  }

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
            {stats.running > 0 ? (
              <span className={styles.active}>· 进行中 {stats.running}</span>
            ) : null}
            {stats.waiting > 0 ? (
              <span className={styles.warn}>· 待处理 {stats.waiting}</span>
            ) : null}
            {stats.error > 0 ? <span className={styles.error}>· 出错 {stats.error}</span> : null}
            {stats.interrupted > 0 ? (
              <span className={styles.muted}>· 已中断 {stats.interrupted}</span>
            ) : null}
          </span>
        </button>
        {canInterruptAll(session, children) ? (
          <Button
            variant="danger"
            size="xs"
            className={styles.stopBtn}
            disabled={!connected || busyStop}
            title="停止全部协作"
            onClick={() => {
              setBusyStop(true);
              void interruptAll(session.id).finally(() => setBusyStop(false));
            }}
          >
            <Icon name="stop" size={11} />
            停止全部
          </Button>
        ) : null}
      </div>

      {open ? (
        <ul className={styles.list} aria-label="协作项列表">
          {children.map((child) => (
            <ChildRow
              key={child.child_id}
              hubId={hubId}
              parent={session}
              child={child}
              open={Boolean(openChild[child.child_id])}
              openTurn={openTurn}
              connected={connected}
              onToggle={() => setOpenChild((m) => ({ ...m, [child.child_id]: !m[child.child_id] }))}
              onToggleTurn={(k) => setOpenTurn((m) => ({ ...m, [k]: !m[k] }))}
            />
          ))}
        </ul>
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
  onToggle: () => void;
  onToggleTurn: (turnKey: string) => void;
}) {
  const { child, parent } = props;
  const models = useModels(child.provider);
  const [badgeText, badgeCls] = STATE_VIEW[childState(child)];
  const modelText = modelLabel(models, child.model, null, false);

  return (
    <li className={styles.item} data-collab-child={child.child_id}>
      <button
        type="button"
        className={styles.childBtn}
        aria-expanded={props.open}
        onClick={props.onToggle}
      >
        <span className={styles.childTop}>
          <span className={styles.chev}>
            <Icon name={props.open ? "chevD" : "chevR"} size={12} />
          </span>
          <VendorMark kind={child.provider} size="mark" />
          <span className={styles.name}>{child.title || "未命名协作"}</span>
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

      {props.open ? (
        child.turns.length === 0 ? (
          <div className={styles.emptyNote}>暂无分轮记录</div>
        ) : (
          <ul className={styles.rounds} aria-label={`${child.title || "协作"}轮次列表`}>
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
                  snapshot={child.archived || parent.archived}
                  onToggle={() => props.onToggleTurn(uiKey)}
                />
              );
            })}
          </ul>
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
          ) : folded.entries.length > 0 ? (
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

const ReadOnlyPart = memo(function ReadOnlyPart({
  parentId,
  part,
}: {
  parentId: string;
  part: Part;
}) {
  const openLink = useCallback((url: string) => handleMarkdownLink(parentId, url), [parentId]);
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
    return text ? <Markdown text={text} onOpenLink={openLink} onCopy={writeClipboard} /> : null;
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
        审批 · {part.tool || part.command} · {label}
      </div>
    );
  }
  const label = part.cancelled
    ? "已取消"
    : part.answer !== null
      ? `已回答：${part.answer}`
      : "待回答";
  const prompt = part.items
    .map((it) => it.prompt.trim())
    .filter(Boolean)
    .join(" / ");
  return (
    <div className={styles.note}>
      提问 · {prompt} · {label}
    </div>
  );
});
