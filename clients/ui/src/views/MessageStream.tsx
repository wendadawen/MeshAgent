// 消息流：流式阶段自适应平滑吐字、思考过程实时可见并在正文出现后自动收起。

import { memo, useEffect, useRef } from "react";
import { Button } from "../components/Button";
import { MarkdownView } from "../components/MarkdownView";
import type { TimelineEntry } from "../state/types";
import { useSmoothText } from "../state/useSmoothText";
import styles from "./MessageStream.module.css";

type AssistantEntryData = Extract<TimelineEntry, { kind: "assistant" }>;

export function MessageStream(props: {
  entries: TimelineEntry[];
  onDecide: (approvalId: string, decision: "allow" | "deny") => Promise<void> | void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const content = useRef<HTMLDivElement>(null);
  const stick = useRef(true);

  useEffect(() => {
    const inner = content.current;
    if (!inner) return;
    const syncScroll = () => {
      const node = box.current;
      if (node && stick.current) {
        node.scrollTop = node.scrollHeight;
      }
    };
    const observer = new ResizeObserver(syncScroll);
    observer.observe(inner);
    syncScroll();
    return () => observer.disconnect();
  }, []);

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
      <div className={styles.inner} ref={content}>
        {props.entries.length === 0 ? <p className={styles.empty}>还没有消息</p> : null}
        {props.entries.map((entry) => (
          <Entry key={entry.key} entry={entry} onDecide={props.onDecide} />
        ))}
      </div>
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
    return <AssistantEntry entry={entry} />;
  },
  (prev, next) => prev.onDecide === next.onDecide && sameEntry(prev.entry, next.entry),
);

function AssistantEntry(props: { entry: AssistantEntryData }) {
  const { entry } = props;
  const thinkingLive = entry.live && !entry.body;
  const smoothBody = useSmoothText(entry.body, entry.live);

  const runningTool = entry.tools.find((tool) => tool.ok === null);
  const active = entry.live || smoothBody.animating;
  const phaseLabel = resolvePhase(entry, Boolean(runningTool), smoothBody.animating);

  return (
    <article className={styles.assistant}>
      {entry.thinking ? (
        thinkingLive ? (
          <LiveThinking text={entry.thinking} />
        ) : (
          <details className={styles.fold}>
            <summary>思考过程</summary>
            <p className={styles.thinkingFull}>{entry.thinking}</p>
          </details>
        )
      ) : null}

      {entry.tools.map((tool) => (
        <details key={tool.callId} className={styles.fold}>
          <summary>
            {tool.ok === null ? "执行中" : tool.ok ? "工具" : "失败"} · {tool.name}
          </summary>
          <p>{tool.inputSummary}</p>
          {tool.outputSummary ? <p>{tool.outputSummary}</p> : null}
        </details>
      ))}

      {smoothBody.text ? (
        <div className={active ? styles.bodyStreaming : undefined}>
          <MarkdownView text={smoothBody.text} />
        </div>
      ) : null}

      {entry.error ? <p className={styles.errorText}>{entry.error}</p> : null}
      {phaseLabel ? (
        <p className={styles.live}>
          <span className={styles.pulseDot} aria-hidden="true" />
          <span>{phaseLabel}</span>
        </p>
      ) : null}
    </article>
  );
}

function LiveThinking(props: { text: string }) {
  const smooth = useSmoothText(props.text, true);
  const box = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const node = box.current;
    if (node) node.scrollTop = node.scrollHeight;
  }, [smooth.text]);

  return (
    <div className={styles.thinkingLive}>
      <div className={styles.thinkingHeader}>
        <span className={styles.pulseDot} aria-hidden="true" />
        <span>思考中</span>
      </div>
      <div className={styles.thinkingScroll} ref={box}>
        {smooth.text}
      </div>
    </div>
  );
}

function resolvePhase(
  entry: AssistantEntryData,
  hasRunningTool: boolean,
  bodyAnimating: boolean,
): string | null {
  if (!entry.live && !bodyAnimating) return null;
  if (bodyAnimating || entry.body) return "输出中…";
  if (hasRunningTool) return "正在执行工具…";
  if (entry.thinking) return null;
  return "正在连接模型…";
}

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
