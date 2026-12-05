// 消息流：思考与工具默认折叠，历史条目记忆化避免流式吐字时全量重渲。

import { memo, useEffect, useRef } from "react";
import { Button } from "../components/Button";
import { MarkdownView } from "../components/MarkdownView";
import type { TimelineEntry } from "../state/types";
import styles from "./MessageStream.module.css";

export function MessageStream(props: {
  entries: TimelineEntry[];
  onDecide: (approvalId: string, decision: "allow" | "deny") => Promise<void> | void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const stick = useRef(true);

  useEffect(() => {
    if (!stick.current) return;
    const raf = window.requestAnimationFrame(() => {
      const node = box.current;
      if (node && stick.current) {
        node.scrollTop = node.scrollHeight;
      }
    });
    return () => window.cancelAnimationFrame(raf);
  }, [props.entries]);

  return (
    <div
      className={styles.stream}
      ref={box}
      onScroll={() => {
        const node = box.current;
        if (!node) return;
        const distance = node.scrollHeight - node.scrollTop - node.clientHeight;
        stick.current = distance < 64;
      }}
    >
      {props.entries.length === 0 ? <p className={styles.empty}>还没有消息</p> : null}
      {props.entries.map((entry) => (
        <Entry key={entry.key} entry={entry} onDecide={props.onDecide} />
      ))}
    </div>
  );
}

const Entry = memo(
  function Entry(props: {
    entry: TimelineEntry;
    onDecide: (approvalId: string, decision: "allow" | "deny") => Promise<void> | void;
  }) {
    const entry = props.entry;
    if (entry.kind === "user") return <div className={styles.user}>{entry.text}</div>;
    if (entry.kind === "error") return <div className={styles.error}>{entry.text}</div>;
    if (entry.kind === "approval") {
      return (
        <div className={styles.approval}>
          <strong>{entry.toolName}</strong>
          <p>{entry.summary}</p>
          {entry.detail ? <p className={styles.detail}>{entry.detail}</p> : null}
          {entry.decision ? (
            <span>{entry.decision === "allow" ? "已允许" : "已拒绝"}</span>
          ) : (
            <div className={styles.actions}>
              <Button variant="primary" onClick={() => void props.onDecide(entry.approvalId, "allow")}>
                允许
              </Button>
              <Button variant="danger" onClick={() => void props.onDecide(entry.approvalId, "deny")}>
                拒绝
              </Button>
            </div>
          )}
        </div>
      );
    }
    return (
      <article className={styles.assistant}>
        {entry.thinking ? (
          <details className={styles.fold}>
            <summary>思考</summary>
            <p>{entry.thinking}</p>
          </details>
        ) : null}
        {entry.body ? <MarkdownView text={entry.body} /> : null}
        {entry.tools.map((tool) => (
          <details key={tool.callId} className={styles.fold}>
            <summary>
              {tool.ok === false ? "失败" : "工具"} · {tool.name}
            </summary>
            <p>{tool.inputSummary}</p>
            {tool.outputSummary ? <p>{tool.outputSummary}</p> : null}
          </details>
        ))}
        {entry.error ? <p className={styles.errorText}>{entry.error}</p> : null}
        {entry.live ? <p className={styles.live}>生成中</p> : null}
      </article>
    );
  },
  (prev, next) => prev.onDecide === next.onDecide && sameEntry(prev.entry, next.entry),
);

function sameEntry(a: TimelineEntry, b: TimelineEntry): boolean {
  if (a === b) return true;
  if (a.kind !== b.kind || a.key !== b.key) return false;
  if (a.kind === "user" && b.kind === "user") return a.text === b.text;
  if (a.kind === "error" && b.kind === "error") return a.text === b.text;
  if (a.kind === "approval" && b.kind === "approval") {
    return a.decision === b.decision && a.summary === b.summary && a.detail === b.detail;
  }
  if (a.kind === "assistant" && b.kind === "assistant") {
    if (
      a.body !== b.body ||
      a.thinking !== b.thinking ||
      a.live !== b.live ||
      a.error !== b.error ||
      a.tools.length !== b.tools.length
    ) {
      return false;
    }
    for (let i = 0; i < a.tools.length; i += 1) {
      const left = a.tools[i];
      const right = b.tools[i];
      if (!left || !right || left.callId !== right.callId || left.ok !== right.ok || left.outputSummary !== right.outputSummary) {
        return false;
      }
    }
    return true;
  }
  return false;
}
