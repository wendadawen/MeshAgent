// 助手回答：按发生顺序渲染思考、正文、工具、审批与提问，末尾是回合页脚。

import { memo, useCallback, useEffect, useRef, useState } from "react";
import { ApprovalCard, QuestionCard } from "../../components/DecisionCards";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { ToolCard, ToolGroup } from "../../components/ToolCard";
import { answer, decide } from "../../state/actions";
import { toolDuration } from "../../state/format";
import { handleMarkdownLink } from "../../state/linkRouter";
import { assistantReplyText } from "../../state/timelineHelpers";
import type { Part, ToolPart, TurnEntry } from "../../state/types";
import { useMesh } from "../../state/store";
import { writeClipboard } from "../../state/ui";
import { useSmoothText } from "../hooks";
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

export const TurnView = memo(function TurnView(props: {
  sessionId: string;
  turn: TurnEntry;
  isLast: boolean;
}) {
  const { turn } = props;
  const isChild = useMesh((s) =>
    Boolean(s.sessions.find((x) => x.id === props.sessionId)?.parent_id),
  );
  const live = turn.state === "live";
  const blocks = groupParts(turn.parts);
  return (
    <article className={styles.turn}>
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
          <PartView
            key={block.part.id}
            sessionId={props.sessionId}
            isChild={isChild}
            part={block.part}
            live={live && block.isTail}
          />
        ),
      )}
      <TurnFooter sessionId={props.sessionId} turn={turn} isLast={props.isLast} />
    </article>
  );
});

function PartView(props: { sessionId: string; isChild: boolean; part: Part; live: boolean }) {
  const { part, sessionId, isChild } = props;
  switch (part.kind) {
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
