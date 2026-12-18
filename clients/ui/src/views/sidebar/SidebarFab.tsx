// 移动端侧栏悬浮新建按钮：监听列表滚动，向下滚动缩圆为纯图标，回到顶部或停顿后恢复。

import { useEffect, useRef, useState, type RefObject } from "react";
import { Icon } from "../../components/Icon";
import styles from "./SidebarFab.module.css";

const COMPACT_SCROLL_THRESHOLD = 16;
const DIRECTION_DELTA = 4;
const IDLE_EXPAND_MS = 650;

export function SidebarFab(props: {
  scrollRef: RefObject<HTMLDivElement | null>;
  disabled?: boolean;
  onClick: () => void;
}) {
  const { scrollRef } = props;
  const [compact, setCompact] = useState(false);
  const lastTopRef = useRef(0);
  const idleTimerRef = useRef<number | null>(null);

  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    lastTopRef.current = el.scrollTop;

    const clearIdle = () => {
      if (idleTimerRef.current !== null) {
        window.clearTimeout(idleTimerRef.current);
        idleTimerRef.current = null;
      }
    };

    const onScroll = () => {
      const top = el.scrollTop;
      const delta = top - lastTopRef.current;
      lastTopRef.current = top;

      clearIdle();
      if (top <= COMPACT_SCROLL_THRESHOLD) {
        setCompact(false);
        return;
      }
      if (delta > DIRECTION_DELTA) {
        setCompact(true);
      } else if (delta < -DIRECTION_DELTA) {
        setCompact(false);
      }
      idleTimerRef.current = window.setTimeout(() => {
        idleTimerRef.current = null;
        setCompact(false);
      }, IDLE_EXPAND_MS);
    };

    el.addEventListener("scroll", onScroll, { passive: true });
    return () => {
      el.removeEventListener("scroll", onScroll);
      clearIdle();
    };
  }, [scrollRef]);

  return (
    <button
      type="button"
      className={compact ? `${styles.fab} ${styles.fabCompact}` : styles.fab}
      data-compact={compact ? "true" : undefined}
      disabled={props.disabled}
      aria-label="新建会话"
      title="新建会话"
      onClick={props.onClick}
    >
      <Icon name="compose" size={18} />
      <span className={styles.label}>新建</span>
    </button>
  );
}
