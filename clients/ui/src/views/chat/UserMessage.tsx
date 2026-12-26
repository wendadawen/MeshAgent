// 正式输入、轮内插话与系统唤醒通知：普通输入保持气泡，后台任务与定时唤醒默认折叠为紧凑系统条。
import { memo, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { anchorChatCollapse, releaseChatStick } from "./chatScrollInput";
import { Icon } from "../../components/Icon";
import { IconButton, ImageAttachments } from "../../components/controls";
import { clock, fullTime } from "../../lib/format";
import {
  parseSystemWakeMessage,
  type SystemWakeMessage,
  type SystemWakeTone,
} from "../../lib/systemMessage";
import type { Draft } from "../../state/types";
import { copyText, openLightbox } from "../../state/ui";
import styles from "./UserMessage.module.css";
import wakeStyles from "./SystemWake.module.css";

const LONG_MSG_CHARS = 600;
const LONG_MSG_LINES = 10;

function isLongUserText(text: string): boolean {
  if (text.length > LONG_MSG_CHARS) return true;
  let breaks = 0;
  for (let i = 0; i < text.length; i += 1) {
    if (text.charCodeAt(i) === 10) {
      breaks += 1;
      if (breaks >= LONG_MSG_LINES) return true;
    }
  }
  return false;
}

const WAKE_TONE_CLASS: Record<SystemWakeTone, string | undefined> = {
  ok: wakeStyles.ok,
  error: wakeStyles.error,
  warn: wakeStyles.warn,
  info: wakeStyles.info,
};

export const UserMessage = memo(function UserMessage({
  entry,
  steer,
  sending,
  searching,
  wakeKey,
  wakeOpen,
  onToggleWake,
  userKey,
  userOpen,
  onToggleUser,
}: {
  entry: Draft & { ts: number };
  steer?: boolean;
  sending?: boolean;
  searching?: boolean;
  wakeKey?: string;
  wakeOpen?: boolean;
  onToggleWake?: (key: string) => void;
  userKey?: string;
  userOpen?: boolean;
  onToggleUser?: (key: string) => void;
}) {
  const [localExpanded, setLocalExpanded] = useState(false);
  const [searchCollapsed, setSearchCollapsed] = useState(false);
  const bubbleWrapRef = useRef<HTMLDivElement>(null);
  const localScopeKey = userKey ?? String(entry.ts);
  useEffect(() => {
    setLocalExpanded(false);
  }, [localScopeKey]);
  useEffect(() => {
    if (!searching) setSearchCollapsed(false);
  }, [searching]);
  const wake = useMemo(
    () => (!steer && entry.images.length === 0 ? parseSystemWakeMessage(entry.text) : null),
    [steer, entry.images.length, entry.text],
  );
  const expanded = onToggleUser && userKey ? Boolean(userOpen) : localExpanded;
  const foldable = useMemo(() => isLongUserText(entry.text), [entry.text]);
  const collapsed = foldable && (searching ? searchCollapsed : !expanded);
  if (wake) {
    return (
      <SystemWakeCard
        wake={wake}
        ts={entry.ts}
        rawText={entry.text}
        forceOpen={Boolean(searching)}
        wakeKey={wakeKey}
        wakeOpen={wakeOpen}
        onToggleWake={onToggleWake}
      />
    );
  }
  const toggleExpand = (event: MouseEvent<HTMLButtonElement>) => {
    if (collapsed) releaseChatStick(event.currentTarget, bubbleWrapRef.current);
    else anchorChatCollapse(event.currentTarget, bubbleWrapRef.current);
    if (searching) {
      setSearchCollapsed((v) => !v);
      return;
    }
    if (onToggleUser && userKey) onToggleUser(userKey);
    else setLocalExpanded((v) => !v);
  };
  return (
    <div className={styles.user}>
      {steer ? <span className={styles.steer}>插话</span> : null}
      <ImageAttachments images={entry.images} onOpen={openLightbox} />
      {entry.text ? (
        foldable ? (
          <div
            ref={bubbleWrapRef}
            className={wakeStyles.bubbleWrap}
            data-user-long={collapsed ? "collapsed" : "open"}
          >
            <div
              className={
                collapsed
                  ? `${styles.bubble} ${wakeStyles.bubbleFull} ${wakeStyles.collapsed}`
                  : `${styles.bubble} ${wakeStyles.bubbleFull}`
              }
            >
              {entry.text}
            </div>
            <button
              type="button"
              className={wakeStyles.toggle}
              aria-expanded={!collapsed}
              onClick={toggleExpand}
            >
              <Icon name={collapsed ? "chevR" : "chevD"} size={12} />
              {collapsed ? "展开全部" : "收起"}
            </button>
          </div>
        ) : (
          <div className={styles.bubble}>{entry.text}</div>
        )
      ) : null}
      {sending ? (
        <div className={wakeStyles.sending}>
          <Icon name="spin" size={11} spin />
          <span>发送中…</span>
        </div>
      ) : (
        <div className={styles.umeta}>
          <span title={fullTime(entry.ts)}>{clock(entry.ts)}</span>
          {entry.text ? (
            <IconButton size="sm" title="复制" onClick={() => copyText(entry.text)}>
              <Icon name="copy" size={12} />
            </IconButton>
          ) : null}
        </div>
      )}
    </div>
  );
});

function SystemWakeCard(props: {
  wake: SystemWakeMessage;
  ts: number;
  rawText: string;
  forceOpen: boolean;
  wakeKey?: string;
  wakeOpen?: boolean;
  onToggleWake?: (key: string) => void;
}) {
  const { wake, ts, rawText, forceOpen, wakeKey, wakeOpen, onToggleWake } = props;
  const [localOpen, setLocalOpen] = useState(false);
  const [searchCollapsed, setSearchCollapsed] = useState(false);
  const cardRef = useRef<HTMLDivElement>(null);
  const localScopeKey = wakeKey ?? `${wake.kind}:${wake.taskId}:${ts}`;
  useEffect(() => {
    setLocalOpen(false);
  }, [localScopeKey]);
  useEffect(() => {
    if (!forceOpen) setSearchCollapsed(false);
  }, [forceOpen]);
  const expanded = onToggleWake ? Boolean(wakeOpen) : localOpen;
  const open = forceOpen ? !searchCollapsed : expanded;
  const toggle = (event: MouseEvent<HTMLButtonElement>) => {
    if (open) anchorChatCollapse(event.currentTarget, cardRef.current);
    else releaseChatStick(event.currentTarget, cardRef.current);
    if (forceOpen) {
      setSearchCollapsed((v) => !v);
      return;
    }
    if (onToggleWake && wakeKey) onToggleWake(wakeKey);
    else setLocalOpen((v) => !v);
  };

  return (
    <div ref={cardRef} className={wakeStyles.card} data-system-wake={wake.kind}>
      <button type="button" className={wakeStyles.head} aria-expanded={open} onClick={toggle}>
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
