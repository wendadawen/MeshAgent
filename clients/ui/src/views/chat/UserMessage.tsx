// 正式输入、轮内插话与系统唤醒通知：普通输入保持气泡，后台任务与定时唤醒默认折叠为紧凑系统条。
import { memo, useMemo, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, ImageAttachments } from "../../components/controls";
import { clock, fullTime } from "../../state/format";
import {
  parseSystemWakeMessage,
  type SystemWakeMessage,
  type SystemWakeTone,
} from "../../state/systemMessage";
import type { Draft } from "../../state/types";
import { copyText, openLightbox } from "../../state/ui";
import styles from "./Flow.module.css";
import wakeStyles from "./SystemWake.module.css";

const WAKE_TONE_CLASS: Record<SystemWakeTone, string | undefined> = {
  ok: wakeStyles.ok,
  error: wakeStyles.error,
  warn: wakeStyles.warn,
  info: wakeStyles.info,
};

export const UserMessage = memo(function UserMessage({
  entry,
  steer,
  searching,
}: {
  entry: Draft & { ts: number };
  steer?: boolean;
  searching?: boolean;
}) {
  const wake = useMemo(
    () => (!steer && entry.images.length === 0 ? parseSystemWakeMessage(entry.text) : null),
    [steer, entry.images.length, entry.text],
  );
  if (wake) {
    return (
      <SystemWakeCard
        wake={wake}
        ts={entry.ts}
        rawText={entry.text}
        forceOpen={Boolean(searching)}
      />
    );
  }
  return (
    <div className={styles.user}>
      {steer ? <span className={styles.steer}>插话</span> : null}
      <ImageAttachments images={entry.images} onOpen={openLightbox} />
      {entry.text ? <div className={styles.bubble}>{entry.text}</div> : null}
      <div className={styles.umeta}>
        <span title={fullTime(entry.ts)}>{clock(entry.ts)}</span>
        {entry.text ? (
          <IconButton size="sm" title="复制" onClick={() => copyText(entry.text)}>
            <Icon name="copy" size={12} />
          </IconButton>
        ) : null}
      </div>
    </div>
  );
});

function SystemWakeCard(props: {
  wake: SystemWakeMessage;
  ts: number;
  rawText: string;
  forceOpen: boolean;
}) {
  const { wake, ts, rawText, forceOpen } = props;
  const [expanded, setExpanded] = useState(false);
  const open = expanded || forceOpen;

  return (
    <div className={wakeStyles.card} data-system-wake={wake.kind}>
      <button
        type="button"
        className={wakeStyles.head}
        aria-expanded={open}
        onClick={() => setExpanded((v) => !v)}
      >
        <span className={wakeStyles.chev}>
          <Icon name={open ? "chevD" : "chevR"} size={12} />
        </span>
        <span className={wakeStyles.kindIco}>
          <Icon name={wake.kind === "bg_task" ? "cpu" : "bell"} size={13} />
        </span>
        <span className={wakeStyles.tag}>{wake.kindLabel}</span>
        <span className={wakeStyles.title} title={wake.title}>
          {wake.title}
        </span>
        <span className={`${wakeStyles.status} ${WAKE_TONE_CLASS[wake.tone] ?? ""}`}>
          {wake.statusLabel}
        </span>
        <span className={wakeStyles.time} title={fullTime(ts)}>
          {clock(ts)}
        </span>
      </button>

      {open ? (
        <div className={wakeStyles.body}>
          <div className={wakeStyles.meta}>
            <span className={wakeStyles.metaInfo} title={`${wake.detailLabel} · ${wake.taskId}`}>
              {wake.detailLabel} · {wake.taskId}
            </span>
            <IconButton size="sm" title="复制完整内容" onClick={() => copyText(rawText)}>
              <Icon name="copy" size={12} />
            </IconButton>
          </div>
          {wake.detail ? (
            wake.kind === "bg_task" ? (
              <pre className={wakeStyles.log}>{wake.detail}</pre>
            ) : (
              <div className={wakeStyles.prompt}>{wake.detail}</div>
            )
          ) : (
            <div className={wakeStyles.empty}>无附加输出</div>
          )}
        </div>
      ) : null}
    </div>
  );
}
