// 正式输入、轮内插话与系统唤醒通知：普通输入保持气泡，后台任务与定时唤醒默认折叠为紧凑系统条。
import { memo, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { notifyChatToggle } from "../../components/chatToggle";
import { Icon } from "../../components/Icon";
import { CopyButton, ImageAttachments } from "../../components/controls";
import { MenuItem } from "../../components/overlays";
import { clock, fullTime } from "../../lib/format";
import {
  parseSystemWakeMessage,
  type SystemWakeMessage,
  type SystemWakeTone,
} from "../../lib/systemMessage";
import type { Draft } from "../../state/types";
import { copyQuietly, copyText, editAgain, openLightbox, quoteToDraft } from "../../state/ui";
import { PressMenu, usePressMenu } from "../PressMenu";
import styles from "./ChatView.module.css";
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
  sessionId,
  entry,
  steer,
  unseen,
  sending,
  searching,
  wakeKey,
  wakeOpen,
  onToggleWake,
  userKey,
  userOpen,
  onToggleUser,
}: {
  sessionId: string;
  entry: Draft & { ts: number };
  steer?: boolean;
  /** 插话没被模型看到，这一轮就结束了。 */
  unseen?: boolean;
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
  const menu = usePressMenu();
  const closeMenu = () => menu.setOpen(false);
  const pressBind = sending
    ? {}
    : {
        onPointerDown: menu.bind.onPointerDown,
        // 选中了文字时右键给系统的复制菜单。
        onContextMenu: (e: MouseEvent) => {
          if (window.getSelection()?.isCollapsed !== false) menu.bind.onContextMenu(e);
        },
      };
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
    notifyChatToggle(event.currentTarget, bubbleWrapRef.current);
    if (searching) {
      setSearchCollapsed((v) => !v);
      return;
    }
    if (onToggleUser && userKey) onToggleUser(userKey);
    else setLocalExpanded((v) => !v);
  };
  return (
    <div className={styles.user}>
      {steer ? <span className={styles.steer}>{unseen ? "插话未送达" : "插话"}</span> : null}
      <ImageAttachments
        images={entry.images}
        // 待发消息没文字也没图，只可能是图片还在处理。
        processing={sending && !entry.text && entry.images.length === 0 ? 1 : 0}
        onOpen={openLightbox}
      />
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
              {...pressBind}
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
          <div className={styles.bubble} {...pressBind}>
            {entry.text}
          </div>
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
            <CopyButton title="复制" text={entry.text} onCopy={copyQuietly} iconSize={12} />
          ) : null}
          {menu.open ? (
            <PressMenu title="消息" label="消息操作" onClose={closeMenu}>
              <MenuItem
                icon="copy"
                label="复制"
                onClick={() => {
                  closeMenu();
                  void copyText(entry.text);
                }}
              />
              <MenuItem
                icon="inter"
                label="引用"
                onClick={() => {
                  closeMenu();
                  quoteToDraft(sessionId, entry.text);
                }}
              />
              <MenuItem
                icon="compose"
                label="重新编辑"
                onClick={() => {
                  closeMenu();
                  editAgain(sessionId, entry);
                }}
              />
            </PressMenu>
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
    notifyChatToggle(event.currentTarget, cardRef.current);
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
            <CopyButton title="复制完整内容" text={rawText} onCopy={copyQuietly} iconSize={12} />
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
