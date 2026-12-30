// 通用页内查找条：统一自动聚焦、输入法防误触、Escape 避让顶层浮层、Enter/Shift+Enter 上下跳转与命中计数。

import { useCallback, useEffect, useRef } from "react";
import { Icon } from "./Icon";
import { IconButton } from "./controls";
import { hasBlockingOverlay, useCompositionGuard } from "./keys";
import { registerEscapeHandler } from "./overlayCore";
import styles from "./InlineSearchBar.module.css";

export function InlineSearchBar(props: {
  query: string;
  total: number;
  activeIndex: number;
  meta?: string;
  placeholder: string;
  inputAriaLabel: string;
  barAriaLabel?: string;
  variant?: "plain" | "boxed";
  clearable?: boolean;
  prevTitle?: string;
  nextTitle?: string;
  closeTitle?: string;
  onChange: (next: string) => void;
  onPrev: () => void;
  onNext: () => void;
  onClose: () => void;
}) {
  const barRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const prevFocusRef = useRef<Element | null>(null);
  const restoreFocusRef = useRef(false);
  const onCloseRef = useRef(props.onClose);
  onCloseRef.current = props.onClose;
  const ime = useCompositionGuard();
  const boxed = props.variant === "boxed";

  const closeWithRestore = useCallback(() => {
    restoreFocusRef.current = true;
    onCloseRef.current();
  }, []);

  useEffect(() => {
    prevFocusRef.current = document.activeElement;
    inputRef.current?.focus({ preventScroll: true });
    inputRef.current?.select();
    return () => {
      if (!restoreFocusRef.current) return;
      restoreFocusRef.current = false;
      const cur = document.activeElement;
      const prev = prevFocusRef.current;
      if (
        prev instanceof HTMLElement &&
        prev.isConnected &&
        !prev.closest("[hidden], [inert]") &&
        !("disabled" in prev && Boolean((prev as HTMLButtonElement).disabled)) &&
        (cur === document.body || cur === null || Boolean(barRef.current?.contains(cur)))
      ) {
        prev.focus({ preventScroll: true });
      }
    };
  }, []);

  useEffect(() => {
    return registerEscapeHandler(() => {
      const bar = barRef.current;
      if (!bar || bar.closest("[hidden], [inert]")) return false;
      let cur: HTMLElement | null = bar;
      while (cur) {
        if (window.getComputedStyle(cur).display === "none") return false;
        cur = cur.parentElement;
      }
      // 多搜索栏并存时优先让当前聚焦的搜索栏响应 Escape，不按纯 LIFO 误关未聚焦实例。
      const activeSearch = document.activeElement?.closest("[data-inline-search-bar]");
      if (activeSearch && activeSearch !== bar) return false;
      if (hasBlockingOverlay(bar)) return false;
      closeWithRestore();
      return true;
    }, 1);
  }, [closeWithRestore]);

  const hasQuery = props.query.trim().length > 0;
  const safeTotal = Number.isFinite(props.total) && props.total > 0 ? Math.trunc(props.total) : 0;
  const rawActive = Number.isFinite(props.activeIndex) ? Math.trunc(props.activeIndex) : 0;
  const clampedActive = safeTotal > 0 ? Math.min(Math.max(0, rawActive), safeTotal - 1) : 0;
  const counter = !hasQuery
    ? ""
    : safeTotal === 0
      ? "0 / 0"
      : `${clampedActive + 1} / ${safeTotal}`;

  return (
    <div
      ref={barRef}
      data-inline-search-bar=""
      className={boxed ? `${styles.bar} ${styles.compact}` : styles.bar}
      role={props.barAriaLabel ? "search" : undefined}
      aria-label={props.barAriaLabel}
      onKeyDown={(e) => {
        if (e.key !== "Escape") return;
        if (ime.shouldIgnoreKeyDown(e)) {
          e.preventDefault();
          e.stopPropagation();
          return;
        }
        // 顶层存在浮层或弹窗时优先交由其消费 Escape（自动排除自身祖先 role="dialog"）。
        if (hasBlockingOverlay(barRef.current)) return;
        e.preventDefault();
        e.stopPropagation();
        closeWithRestore();
      }}
    >
      <div className={boxed ? `${styles.field} ${styles.boxed}` : styles.field}>
        <Icon name="search" size={boxed ? 13 : 14} className={styles.ico} />
        <input
          ref={inputRef}
          type="text"
          className={styles.input}
          value={props.query}
          placeholder={props.placeholder}
          aria-label={props.inputAriaLabel}
          onChange={(e) => props.onChange(e.target.value)}
          onCompositionStart={ime.onCompositionStart}
          onCompositionEnd={ime.onCompositionEnd}
          onKeyDown={(e) => {
            if (ime.shouldIgnoreKeyDown(e)) {
              if (e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
              }
              return;
            }
            if (e.key === "Escape") {
              if (hasBlockingOverlay(barRef.current)) return;
              e.preventDefault();
              e.stopPropagation();
              closeWithRestore();
            } else if (e.key === "Enter") {
              e.preventDefault();
              if (props.total > 0) {
                if (e.shiftKey) props.onPrev();
                else props.onNext();
              }
            }
          }}
        />
        {props.clearable && props.query ? (
          <button
            type="button"
            className={styles.clear}
            aria-label="清空"
            onClick={() => {
              props.onChange("");
              inputRef.current?.focus({ preventScroll: true });
            }}
          >
            <Icon name="x" size={12} />
          </button>
        ) : null}
      </div>
      {props.meta ? <span className={styles.meta}>{props.meta}</span> : null}
      {counter ? <span className={styles.count}>{counter}</span> : null}
      <IconButton
        size="sm"
        title={props.prevTitle ?? "上一条匹配"}
        disabled={props.total === 0}
        onClick={props.onPrev}
      >
        <Icon name="up" size={13} />
      </IconButton>
      <IconButton
        size="sm"
        title={props.nextTitle ?? "下一条匹配"}
        disabled={props.total === 0}
        onClick={props.onNext}
      >
        <Icon name="down" size={13} />
      </IconButton>
      <IconButton size="sm" title={props.closeTitle ?? "关闭搜索"} onClick={closeWithRestore}>
        <Icon name="x" size={13} />
      </IconButton>
    </div>
  );
}
