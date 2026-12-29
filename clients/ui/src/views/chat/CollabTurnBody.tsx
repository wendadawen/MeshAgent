// 协作轮次只读回放正文：从 Collaboration.tsx 拆出以保持单文件精简并隔离重渲染。

import { memo, useCallback } from "react";
import { ImageAttachments } from "../../components/controls";
import { Markdown } from "../../components/Markdown";
import { ToolCard } from "../../components/ToolCard";
import { errorLine } from "../../state/errors";
import { toolDuration } from "../../lib/format";
import { handleMarkdownLink } from "../../state/linkRouter";
import { assistantReplyText } from "../../state/timelineHelpers";
import type { Entry, Part } from "../../state/types";
import { openLightbox, writeClipboard } from "../../state/ui";
import { anchorChatCollapse, releaseChatStick } from "./chatScrollInput";
import styles from "./Collaboration.module.css";

export const ReadOnlyEntry = memo(function ReadOnlyEntry({
  parentId,
  entry,
}: {
  parentId: string;
  entry: Entry;
}) {
  if (entry.kind === "user") {
    return (
      <div className={styles.prompt}>
        {entry.images.length > 0 ? (
          <ImageAttachments images={entry.images} onOpen={openLightbox} />
        ) : null}
        {entry.text}
      </div>
    );
  }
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
});

const ReadOnlyPart = memo(function ReadOnlyPart({
  parentId,
  part,
}: {
  parentId: string;
  part: Part;
}) {
  const openLink = useCallback((url: string) => handleMarkdownLink(parentId, url), [parentId]);
  if (part.kind === "steer") {
    return (
      <div className={styles.prompt}>
        {part.images.length > 0 ? (
          <ImageAttachments images={part.images} onOpen={openLightbox} />
        ) : null}
        {part.text ? `补充：${part.text}` : "补充图片"}
      </div>
    );
  }
  if (part.kind === "think") {
    return (
      <details
        className={styles.note}
        onToggle={(e) => {
          if (e.currentTarget.open) releaseChatStick(e.currentTarget, e.currentTarget);
          else anchorChatCollapse(e.currentTarget, e.currentTarget);
        }}
      >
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
        duration={
          typeof part.durationMs === "number" &&
          Number.isFinite(part.durationMs) &&
          part.durationMs >= 0
            ? toolDuration(part.durationMs)
            : null
        }
        onCopy={writeClipboard}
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
