// 助手回答：按发生顺序渲染思考、正文、工具、审批与提问，末尾是回合页脚。

import { memo, useCallback, useEffect, useRef, useState } from "react";
import { ApprovalCard, HistoryApprovalCard, QuestionCard } from "../../components/DecisionCards";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { NativeAgents } from "../../components/NativeAgents";
import { ToolCard, ToolGroup, toolSummary } from "../../components/ToolCard";
import { answer, decide, decideHistory } from "../../state/actions";
import { titleOf, toolDuration } from "../../state/format";
import { handleMarkdownLink } from "../../state/linkRouter";
import { assistantReplyText } from "../../state/timelineHelpers";
import type { ApprovalPart, Part, ToolPart, TurnEntry } from "../../state/types";
import { historyBlockReason, useMesh } from "../../state/store";
import { writeClipboard } from "../../state/ui";
import { useSmoothText } from "../hooks";
import { UserMessage } from "./UserMessage";
import { TurnFooter } from "./TurnFooter";
import styles from "./Flow.module.css";

type RenderBlock =
  | { kind: "part"; part: Part; isTail: boolean }
  | { kind: "tool_group"; key: string; items: ToolPart[]; isTail: boolean };

/** 将相邻且数量 ≥ 2 的连续工具调用聚合成一组，保留与思考/正文/审批的精确交错顺序。 */
function groupParts(parts: Part[]): RenderBlock[] {
  const blocks: RenderBlock[] = [];
  const lastIndex = parts.length - 1;
  let i = 0;
  while (i < parts.length) {
    const current = parts[i];
    if (!current) break;
    if (current.kind !== "tool") {
      blocks.push({ kind: "part", part: current, isTail: i === lastIndex });
      i += 1;
      continue;
    }
    const batch: ToolPart[] = [current];
    let j = i + 1;
    while (j < parts.length) {
      const next = parts[j];
      if (!next || next.kind !== "tool") break;
      batch.push(next);
      j += 1;
    }
    const isTail = j - 1 === lastIndex;
    if (batch.length === 1) {
      blocks.push({ kind: "part", part: current, isTail });
    } else {
      blocks.push({ kind: "tool_group", key: `tg:${current.id}`, items: batch, isTail });
    }
    i = j;
  }
  return blocks;
}

function pending(part: Part) {
  return (
    (part.kind === "question" && !part.cancelled && part.answer === null) ||
    (part.kind === "approval" && !part.cancelled && part.decision === null)
  );
}

export const TurnView = memo(function TurnView(props: {
  sessionId: string;
  turn: TurnEntry;
  isLast: boolean;
  searching?: boolean;
}) {
  const { turn } = props;
  const isChild = useMesh((s) =>
    Boolean(s.sessions.find((x) => x.id === props.sessionId)?.parent_id),
  );
  const live = turn.state === "live";
  const [expanded, setExpanded] = useState(false);
  // 只折叠已有正式答复的成功轮次，保留失败现场，不能把待处理卡片藏进过程里。
  const tail = turn.parts.at(-1);
  const answered =
    turn.state === "done" &&
    tail?.kind === "text" &&
    Boolean(assistantReplyText(tail.text, false).trim());
  const foldable =
    answered &&
    turn.parts.some((part) => part !== tail && part.kind !== "steer") &&
    !turn.parts.some(pending);
  const showSteps = !foldable || expanded || props.searching;
  const tools = foldable ? turn.parts.filter((p) => p.kind === "tool") : [];
  const summary = tools.length ? toolSummary(tools) : null;
  // 已按整轮展开时直接还原每个工具，不再要求用户点第二层分组。
  const blocks: RenderBlock[] = foldable
    ? (showSteps
        ? turn.parts
        : turn.parts.filter((part) => part === tail || part.kind === "steer")
      ).map((part) => ({
        kind: "part",
        part,
        isTail: part === tail,
      }))
    : groupParts(turn.parts);
  return (
    <article className={styles.turn} data-turn-id={turn.turnId || undefined}>
      {turn.parts.length === 0 && live ? (
        <div className={styles.waiting}>
          <span className={styles.dots}>
            <i />
            <i />
            <i />
          </span>
          等待回复…
        </div>
      ) : null}
      {foldable && !props.searching ? (
        <button
          type="button"
          className={styles.steps}
          aria-expanded={expanded}
          aria-label={[expanded ? "收起执行过程" : "查看执行过程", summary?.title]
            .filter(Boolean)
            .join(" · ")}
          onClick={() => setExpanded((v) => !v)}
        >
          <Icon name={expanded ? "chevD" : "chevR"} size={14} />
          <span>{expanded ? "收起执行过程" : (summary?.title ?? "查看执行过程")}</span>
          {summary && !expanded ? (
            <span className={styles.stepsMeta}>{summary.breakdown}</span>
          ) : null}
        </button>
      ) : null}
      {blocks.map((block) =>
        block.kind === "tool_group" ? (
          <ToolGroup
            key={block.key}
            live={live && block.isTail}
            totalDuration={
              block.items.some((item) => item.durationMs !== null)
                ? toolDuration(block.items.reduce((sum, item) => sum + (item.durationMs ?? 0), 0))
                : null
            }
            items={block.items.map((item) => ({
              id: item.id,
              name: item.name,
              input: item.input,
              output: item.output,
              ok: item.ok,
              duration: item.durationMs === null ? null : toolDuration(item.durationMs),
            }))}
          />
        ) : (
          <div
            key={block.part.id}
            data-needs-input={pending(block.part) || undefined}
            data-request-id={
              block.part.kind === "approval" || block.part.kind === "question"
                ? block.part.id
                : undefined
            }
            data-reply-start={(props.isLast && answered && block.isTail) || undefined}
            data-turn-reply-start={(answered && block.isTail) || undefined}
          >
            <PartView
              sessionId={props.sessionId}
              isChild={isChild}
              part={block.part}
              live={live && block.isTail}
            />
          </div>
        ),
      )}
      {turn.nativeAgents?.length ? <NativeAgents agents={turn.nativeAgents} live={live} /> : null}
      <TurnFooter sessionId={props.sessionId} turn={turn} isLast={props.isLast} />
    </article>
  );
});

function PartView(props: { sessionId: string; isChild: boolean; part: Part; live: boolean }) {
  const { part, sessionId, isChild } = props;
  switch (part.kind) {
    case "steer":
      return <UserMessage steer entry={part} />;
    case "think":
      return <Thinking text={part.text} live={props.live} />;
    case "text": {
      const text = assistantReplyText(part.text, props.live);
      return text ? <LiveMarkdown sessionId={sessionId} text={text} live={props.live} /> : null;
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
      if (part.history === true) return <HistoryApproval sessionId={sessionId} part={part} />;
      return (
        <ApprovalCard
          tool={part.tool}
          command={part.command}
          reason={part.reason}
          decision={part.decision}
          by={part.by}
          isChild={isChild}
          awaitingParent={part.awaitingParent}
          cancelled={part.cancelled}
          onDecide={(d) => void decide(sessionId, part.id, d)}
        />
      );
    case "question":
      return (
        <QuestionCard
          prompt={part.prompt}
          options={part.options}
          items={part.items}
          answer={part.answer}
          by={part.by}
          isChild={isChild}
          awaitingParent={part.awaitingParent}
          cancelled={part.cancelled}
          onAnswer={(text) => void answer(sessionId, part.id, text)}
        />
      );
  }
}

function LiveMarkdown(props: { sessionId: string; text: string; live: boolean }) {
  const shown = useSmoothText(props.text, props.live);
  const openLink = useCallback(
    (url: string) => handleMarkdownLink(props.sessionId, url),
    [props.sessionId],
  );
  return (
    <Markdown
      text={shown}
      streaming={props.live || shown !== props.text}
      onOpenLink={openLink}
      onCopy={writeClipboard}
    />
  );
}

function HistoryApproval({ sessionId, part }: { sessionId: string; part: ApprovalPart }) {
  const hubId = useMesh((s) => s.hubId);
  const serverNodeId = useMesh((s) =>
    s.connection.state === "connected" ? s.connection.server.node_id : null,
  );
  const linkId = useMesh((s) => s.currentLink?.id);
  const blocked = useMesh((s) => historyBlockReason(s, sessionId));
  const sessions = useMesh((s) => s.sessions);
  const candidates =
    part.decision === null && !part.cancelled && !blocked
      ? sessions.filter((s) => Boolean(s.id) && s.id !== sessionId && !s.archived)
      : [];
  // 窄屏原生选择器会截掉长标题的尾部，区分信息放在前面；短 ID 碰撞时展示完整 ID。
  const compact = new Set(candidates.map((s) => s.id.slice(-8))).size === candidates.length;
  const sources = candidates.map((s) => ({
    value: s.id,
    label: `${compact ? s.id.slice(-8) : s.id} · ${titleOf(s)}`,
    description: `${titleOf(s)} · ${s.cwd || "无项目"} · ${s.id}`,
  }));
  const source = part.historySourceId
    ? sessions.find((s) => s.id === part.historySourceId)
    : undefined;
  const reason = part.reason || part.command;
  const scopeKey = JSON.stringify([hubId, serverNodeId, linkId, sessionId, part.id, part.ts]);
  return (
    <HistoryApprovalCard
      scopeKey={scopeKey}
      reason={reason}
      decision={part.decision}
      cancelled={part.cancelled}
      blocked={blocked}
      sources={sources}
      grantedSource={source ? `${titleOf(source)} · ${source.id}` : part.historySourceId}
      onRespond={(sourceId) => decideHistory(hubId, sessionId, part, sourceId)}
    />
  );
}

function Thinking(props: { text: string; live: boolean }) {
  const [open, setOpen] = useState(false);
  const shown = useSmoothText(props.text, props.live);
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (props.live && box.current) box.current.scrollTop = box.current.scrollHeight;
  }, [shown, props.live]);

  if (props.live) {
    return (
      <div>
        <div className={styles.thinkHead}>
          <Icon name="spark" size={14} className={styles.thinkSpin} />
          <span className={styles.shimmer}>思考中…</span>
        </div>
        <div className={`${styles.thinkBody} ${styles.thinkLive}`} ref={box}>
          {shown}
        </div>
      </div>
    );
  }
  return (
    <div className={open ? styles.thinkOpen : undefined}>
      <button type="button" className={styles.thinkHead} onClick={() => setOpen((v) => !v)}>
        <Icon name="chevR" size={12} className={styles.chev} />
        思考过程 · 约 {props.text.replace(/\s/g, "").length} 字
      </button>
      {open ? <div className={styles.thinkBody}>{props.text}</div> : null}
    </div>
  );
}
