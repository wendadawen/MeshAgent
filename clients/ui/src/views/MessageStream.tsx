// 交错式居中消息流：时间分隔、用户消息、审批/提问卡片、助手回答与回到底部悬浮胶囊。

import { memo, useEffect, useRef, useState } from "react";
import { ApprovalCard, QuestionCard } from "../components/ApprovalCard";
import { Icon, VENDOR_LABELS, VendorBadge } from "../components/Icon";
import { formatClock, formatStamp, shortPath } from "../state/prefs";
import type { ApprovalDecision, ImageAttachment, Session, TimelineEntry } from "../state/types";
import { AssistantBlock } from "./AssistantTurn";
import styles from "./MessageStream.module.css";

const DIVIDER_GAP_MS = 30 * 60_000;

export function MessageStream(props: {
  session: Session;
  entries: TimelineEntry[];
  onDecide: (approvalId: string, decision: ApprovalDecision) => void;
  onAnswer: (questionId: string, answer: string) => void;
  onRetry: (text: string, images: ImageAttachment[]) => void;
  onCopyNotice: (msg: string) => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const content = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const [away, setAway] = useState(false);
  const [lightboxSrc, setLightboxSrc] = useState<string | null>(null);

  useEffect(() => {
    const inner = content.current;
    if (!inner) return;
    const sync = () => {
      const node = box.current;
      if (node && stick.current) node.scrollTop = node.scrollHeight;
    };
    const observer = new ResizeObserver(sync);
    observer.observe(inner);
    sync();
    return () => observer.disconnect();
  }, [props.session.id]);

  const jumpBottom = () => {
    stick.current = true;
    setAway(false);
    const node = box.current;
    if (node) node.scrollTo({ top: node.scrollHeight, behavior: "smooth" });
  };

  return (
    <div className={styles.wrap}>
      <div
        className={styles.scroll}
        ref={box}
        onScroll={() => {
          const node = box.current;
          if (!node) return;
          const dist = node.scrollHeight - node.scrollTop - node.clientHeight;
          const near = dist < 72;
          stick.current = near;
          setAway(!near);
        }}
      >
        <div className={styles.flow} ref={content}>
          {props.entries.length === 0 ? (
            <div className={styles.empty}>
              <VendorBadge kind={props.session.provider} size="lg" />
              <h2>{props.session.title}</h2>
              <div className={styles.emptyMeta}>
                <span>{VENDOR_LABELS[props.session.provider]}</span>
                <span>{props.session.model}</span>
                {props.session.effort ? <span>{props.session.effort}</span> : null}
                <span>{props.session.cwd ? shortPath(props.session.cwd) : "无项目"}</span>
              </div>
            </div>
          ) : (
            props.entries.map((entry, idx) => {
              const prev = idx > 0 ? props.entries[idx - 1] : null;
              const showTime = !prev || entry.ts - prev.ts >= DIVIDER_GAP_MS;
              return (
                <div key={entry.key}>
                  {showTime ? <div className={styles.timeDiv}>{formatStamp(entry.ts)}</div> : null}
                  <EntryRow
                    entry={entry}
                    onDecide={props.onDecide}
                    onAnswer={props.onAnswer}
                    onRetry={props.onRetry}
                    onCopyNotice={props.onCopyNotice}
                    onOpenImage={setLightboxSrc}
                  />
                </div>
              );
            })
          )}
        </div>
      </div>
      {away ? (
        <button type="button" className={styles.toBot} onClick={jumpBottom}>
          <Icon name="down" size={14} />
          <span>回到底部</span>
        </button>
      ) : null}
      {lightboxSrc ? (
        <div className={styles.lightbox} onClick={() => setLightboxSrc(null)}>
          <img src={lightboxSrc} alt="大图预览" />
          <button type="button" className={styles.lbClose} aria-label="关闭">
            <Icon name="x" size={18} />
          </button>
        </div>
      ) : null}
    </div>
  );
}

const EntryRow = memo(function EntryRow(props: {
  entry: TimelineEntry;
  onDecide: (approvalId: string, decision: ApprovalDecision) => void;
  onAnswer: (questionId: string, answer: string) => void;
  onRetry: (text: string, images: ImageAttachment[]) => void;
  onCopyNotice: (msg: string) => void;
  onOpenImage: (src: string) => void;
}) {
  const { entry } = props;
  if (entry.kind === "user") {
    return (
      <div className={styles.userMsg}>
        {entry.images.length > 0 ? (
          <div className={styles.imgRow}>
            {entry.images.map((img, i) => {
              const src = `data:${img.mime_type};base64,${img.data_base64}`;
              return (
                <button
                  key={`${img.name}-${i}`}
                  type="button"
                  className={styles.imgBtn}
                  onClick={() => props.onOpenImage(src)}
                >
                  <img className={styles.userImg} src={src} alt={img.name} />
                </button>
              );
            })}
          </div>
        ) : null}
        {entry.text ? <div className={styles.bubble}>{entry.text}</div> : null}
        <div className={styles.userMeta}>
          <span>{formatClock(entry.ts)}</span>
          {entry.text ? (
            <button
              type="button"
              className={styles.miniBtn}
              title="复制消息"
              onClick={() => {
                void navigator.clipboard?.writeText(entry.text).then(() => props.onCopyNotice("已复制"));
              }}
            >
              <Icon name="copy" size={12} />
            </button>
          ) : null}
        </div>
      </div>
    );
  }
  if (entry.kind === "model_changed") {
    return (
      <div className={styles.note}>
        <span>
          模型切换为 {entry.model}
          {entry.effort ? ` · ${entry.effort}` : ""}
          {entry.fast ? " · 快速" : ""}
        </span>
      </div>
    );
  }
  if (entry.kind === "error") {
    return <div className={styles.errorBanner}>{entry.text}</div>;
  }
  if (entry.kind === "approval") {
    return (
      <div className={styles.msg}>
        <ApprovalCard
          toolName={entry.toolName}
          summary={entry.summary}
          detail={entry.detail}
          decision={entry.decision}
          resolvedBy={entry.resolvedBy}
          onDecide={(d) => props.onDecide(entry.approvalId, d)}
        />
      </div>
    );
  }
  if (entry.kind === "question") {
    return (
      <div className={styles.msg}>
        <QuestionCard
          prompt={entry.prompt}
          options={entry.options}
          answer={entry.answer}
          resolvedBy={entry.resolvedBy}
          onAnswer={(ans) => props.onAnswer(entry.questionId, ans)}
        />
      </div>
    );
  }
  return <AssistantBlock entry={entry} onRetry={props.onRetry} onCopyNotice={props.onCopyNotice} />;
});
