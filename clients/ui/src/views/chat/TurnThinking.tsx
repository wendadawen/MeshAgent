// 思考块折叠与流式尾窗渲染：支持搜索命中全量展开与收起不锁死内部展开态。

import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import { tick } from "../../lib/format";
import { handleMarkdownLink } from "../../state/linkRouter";
import { useMesh } from "../../state/store";
import { writeClipboard } from "../../state/ui";
import { useNow, useSmoothText } from "../hooks";
import { anchorChatCollapse, releaseChatStick } from "./chatScrollInput";
import styles from "./Flow.module.css";

// 限制在 Markdown 增量分块阈值（320）内，实时滑窗直接走单块 light 渲染，彻底避免 60fps 重复分块与冲刷全局缓存。
const LIVE_THINK_WINDOW_CHARS = 318;

function tailWindow(text: string): string {
  if (text.length <= LIVE_THINK_WINDOW_CHARS) return text;
  let start = text.length - LIVE_THINK_WINDOW_CHARS;
  const code = text.charCodeAt(start);
  // 跳过低代理项，避免截取尾部时切碎 Emoji。
  if (code >= 0xdc00 && code <= 0xdfff) start += 1;
  return `…${text.slice(start)}`;
}

export const Thinking = memo(function Thinking(props: {
  partId: string;
  text: string;
  live: boolean;
  sessionId?: string;
  startTs?: number;
  active?: boolean;
  forceOpen?: boolean;
  searchHit?: boolean;
  controlledOpen?: boolean;
  onToggleOpen?: (id: string) => void;
}) {
  const openLink = useCallback(
    (url: string) => {
      const sid = props.sessionId ?? useMesh.getState().activeId;
      if (sid) handleMarkdownLink(sid, url);
    },
    [props.sessionId],
  );
  const [localOpen, setLocalOpen] = useState(false);
  const [searchCollapsed, setSearchCollapsed] = useState(false);
  const thinkRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!props.forceOpen) setSearchCollapsed(false);
  }, [props.forceOpen]);
  const open = props.onToggleOpen ? Boolean(props.controlledOpen) : localOpen;
  const isOpen = props.forceOpen ? !searchCollapsed : open;
  const shown = useSmoothText(props.text, props.live);
  const liveBody = useMemo(
    () => (props.live ? (props.searchHit ? props.text : tailWindow(shown)) : ""),
    [props.live, props.searchHit, props.text, shown],
  );
  const now = useNow(
    props.live && props.active !== false && props.startTs !== undefined ? 1000 : null,
  );
  const elapsed = props.live && props.startTs !== undefined ? tick(now - props.startTs) : null;

  if (props.live) {
    return (
      <div data-search-part-hit={props.searchHit ? "" : undefined}>
        <div className={styles.thinkHead}>
          <Icon name="spark" size={13} className={styles.thinkSpin} />
          <span className={styles.shimmer}>思考中</span>
          {elapsed ? <span className={styles.thinkElapsed}>· {elapsed}</span> : null}
        </div>
        {liveBody ? (
          <div className={styles.thinkLiveWrap}>
            <div className={`${styles.thinkBody} ${styles.thinkLive}`}>
              <div className={styles.thinkMd}>
                <Markdown
                  text={liveBody}
                  streaming={!props.searchHit}
                  onOpenLink={openLink}
                  onCopy={writeClipboard}
                />
              </div>
            </div>
          </div>
        ) : null}
      </div>
    );
  }
  return (
    <div
      ref={thinkRef}
      className={isOpen ? styles.thinkOpen : undefined}
      data-search-part-hit={props.searchHit ? "" : undefined}
    >
      <button
        type="button"
        className={styles.thinkHead}
        aria-expanded={isOpen}
        onClick={(e) => {
          if (isOpen) anchorChatCollapse(e.currentTarget, thinkRef.current);
          else releaseChatStick(e.currentTarget, thinkRef.current);
          if (props.forceOpen) {
            setSearchCollapsed((v) => !v);
            return;
          }
          if (props.onToggleOpen) props.onToggleOpen(props.partId);
          else setLocalOpen((v) => !v);
        }}
      >
        <Icon name="chevR" size={12} className={styles.chev} />
        思考过程
      </button>
      {isOpen ? (
        <div className={styles.thinkBody}>
          <div className={styles.thinkMd}>
            <Markdown text={props.text} onOpenLink={openLink} onCopy={writeClipboard} />
          </div>
        </div>
      ) : null}
    </div>
  );
});
