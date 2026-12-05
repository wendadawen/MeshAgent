// 单个助手回答块：严格按顺序交错渲染思考/正文/工具，附带实时计时与回合页脚。

import { useEffect, useRef, useState } from "react";
import { Button } from "../components/Button";
import { Icon } from "../components/Icon";
import { MarkdownView } from "../components/MarkdownView";
import { ToolCard } from "../components/ToolCard";
import { formatClock, formatDuration, shortTokens } from "../state/prefs";
import type { ImageAttachment, TimelineEntry } from "../state/types";
import { useSmoothText } from "../state/useSmoothText";
import styles from "./MessageStream.module.css";

type AssistantData = Extract<TimelineEntry, { kind: "assistant" }>;

export function AssistantBlock(props: {
  entry: AssistantData;
  onRetry: (text: string, images: ImageAttachment[]) => void;
  onCopyNotice: (msg: string) => void;
}) {
  const { entry } = props;
  const lastIdx = entry.segments.length - 1;
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    if (!entry.live) return;
    const id = window.setInterval(() => setNow(Date.now()), 500);
    return () => window.clearInterval(id);
  }, [entry.live]);

  const fullText = entry.segments
    .filter((s) => s.kind === "text")
    .map((s) => s.text)
    .join("\n\n");

  return (
    <article className={styles.asst}>
      {entry.segments.length === 0 && entry.live ? (
        <div className={styles.waiting}>
          <span className={styles.dots} aria-hidden="true">
            <i />
            <i />
            <i />
          </span>
          <span>等待回复…</span>
        </div>
      ) : null}

      {entry.segments.map((seg, idx) => {
        const isLast = idx === lastIdx;
        if (seg.kind === "thinking") {
          return <ThinkingSeg key={seg.id} text={seg.text} live={entry.live && isLast} />;
        }
        if (seg.kind === "text") {
          return <TextSeg key={seg.id} text={seg.text} live={entry.live && isLast} />;
        }
        return (
          <ToolCard
            key={seg.callId}
            name={seg.name}
            inputSummary={seg.inputSummary}
            outputSummary={seg.outputSummary}
            ok={seg.ok}
          />
        );
      })}

      {entry.error && !entry.interrupted ? <p className={styles.errLine}>{entry.error}</p> : null}

      {entry.live ? (
        <div className={styles.footerLive}>
          <span>已运行 {formatDuration(Math.max(0, now - entry.ts))}</span>
        </div>
      ) : (
        <div className={styles.footer}>
          {entry.interrupted ? <span className={styles.interrupted}>已打断</span> : null}
          {entry.error && !entry.interrupted ? <span className={styles.errTag}>执行失败</span> : null}
          {entry.finishedAt ? (
            <span title={new Date(entry.finishedAt).toLocaleString()}>完成于 {formatClock(entry.finishedAt)}</span>
          ) : null}
          {entry.durationMs > 0 ? <span>用时 {formatDuration(entry.durationMs)}</span> : null}
          {entry.waitMs >= 1000 ? <span>等你 {formatDuration(entry.waitMs)}</span> : null}
          {entry.usage && entry.usage.total_tokens > 0 ? (
            <span>{shortTokens(entry.usage.total_tokens)} tokens</span>
          ) : null}
          {entry.model ? <span className={styles.mono}>{entry.model}</span> : null}
          {fullText ? (
            <button
              type="button"
              className={styles.miniBtn}
              title="复制回答"
              onClick={() => {
                void navigator.clipboard?.writeText(fullText).then(() => props.onCopyNotice("已复制回答"));
              }}
            >
              <Icon name="copy" size={12} />
            </button>
          ) : null}
          {entry.error && !entry.interrupted && entry.retryText ? (
            <Button
              variant="secondary"
              size="xs"
              onClick={() => props.onRetry(entry.retryText ?? "", entry.retryImages)}
            >
              <Icon name="refresh" size={12} />
              <span>重试</span>
            </Button>
          ) : null}
        </div>
      )}
    </article>
  );
}

function ThinkingSeg(props: { text: string; live: boolean }) {
  const [open, setOpen] = useState(false);
  const smooth = useSmoothText(props.text, props.live);
  const box = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (props.live && box.current) box.current.scrollTop = box.current.scrollHeight;
  }, [smooth.text, props.live]);

  if (props.live) {
    return (
      <div className={styles.think}>
        <div className={styles.thinkHead}>
          <span className={styles.shimmer}>思考中</span>
        </div>
        <div className={styles.thinkLive} ref={box}>
          {smooth.text}
        </div>
      </div>
    );
  }
  return (
    <div className={open ? `${styles.think} ${styles.thinkOpen}` : styles.think}>
      <button type="button" className={styles.thinkHead} onClick={() => setOpen((v) => !v)}>
        <Icon name="chevR" size={13} className={styles.chev} />
        <span>思考过程 · 约 {props.text.length} 字</span>
      </button>
      {open ? <div className={styles.thinkBody}>{props.text}</div> : null}
    </div>
  );
}

function TextSeg(props: { text: string; live: boolean }) {
  const smooth = useSmoothText(props.text, props.live);
  return <MarkdownView text={smooth.text} streaming={props.live || smooth.animating} />;
}
