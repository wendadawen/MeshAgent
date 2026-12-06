// 助手回答：按发生顺序渲染思考、正文、工具、审批与提问，末尾是回合页脚。

import { memo, useEffect, useRef, useState } from "react";
import { ApprovalCard, QuestionCard } from "../../components/DecisionCards";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { ToolCard } from "../../components/ToolCard";
import { answer, decide } from "../../state/actions";
import { openExternalUrl } from "../../state/connection";
import { toolDuration } from "../../state/format";
import type { Part, TurnEntry } from "../../state/types";
import { writeClipboard } from "../../state/ui";
import { useSmoothText } from "../hooks";
import { TurnFooter } from "./TurnFooter";
import styles from "./Flow.module.css";

export const TurnView = memo(function TurnView(props: {
  sessionId: string;
  turn: TurnEntry;
  isLast: boolean;
}) {
  const { turn } = props;
  const live = turn.state === "live";
  const last = turn.parts.length - 1;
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
      {turn.parts.map((part, i) => (
        <PartView key={part.id} sessionId={props.sessionId} part={part} live={live && i === last} />
      ))}
      <TurnFooter sessionId={props.sessionId} turn={turn} isLast={props.isLast} />
    </article>
  );
});

function PartView(props: { sessionId: string; part: Part; live: boolean }) {
  const { part, sessionId } = props;
  switch (part.kind) {
    case "think":
      return <Thinking text={part.text} live={props.live} />;
    case "text":
      return <LiveMarkdown text={part.text} live={props.live} />;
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
          cancelled={part.cancelled}
          onDecide={(d) => void decide(sessionId, part.id, d)}
        />
      );
    case "question":
      return (
        <QuestionCard
          prompt={part.prompt}
          options={part.options}
          answer={part.answer}
          by={part.by}
          cancelled={part.cancelled}
          onAnswer={(text) => void answer(sessionId, part.id, text)}
        />
      );
  }
}

function LiveMarkdown(props: { text: string; live: boolean }) {
  const shown = useSmoothText(props.text, props.live);
  return (
    <Markdown
      text={shown}
      streaming={props.live || shown !== props.text}
      onOpenLink={openExternalUrl}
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
          <Icon name="spark" size={14} />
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
