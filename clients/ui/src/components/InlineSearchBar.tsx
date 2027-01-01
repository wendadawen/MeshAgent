// 通用页内/浮层查找条：统一自动聚焦、输入法防误触、Escape 避让顶层浮层、Enter/↑↓ 跳转与命中计数（同时服务文件内搜索与 Diff 浮层搜索）。

import { memo, useCallback, useEffect, useRef } from "react";
import { Icon } from "./Icon";
import { IconButton } from "./controls";
import { hasBlockingOverlay, useCompositionGuard } from "./keys";
import { registerEscapeHandler } from "./overlayCore";
import styles from "./SearchControls.module.css";

export const InlineSearchBar = memo(function InlineSearchBar(props: {
  query: string;
  total: number;
  activeIndex: number;
  truncated?: boolean;
  focusTick?: number;
  meta?: string;
  placeholder: string;
  inputAriaLabel: string;
  barAriaLabel?: string;
  variant?: "plain" | "boxed";
  floating?: boolean;
  clearable?: boolean;
  arrowNav?: boolean;
  preserveSpaces?: boolean;
  prevTitle?: string;
  nextTitle?: string;
  closeTitle?: string;
  prevAriaLabel?: string;
  nextAriaLabel?: string;
  closeAriaLabel?: string;
  clearAriaLabel?: string;
  onChange: (next: string) => void;
  onPrev: () => void;
  onNext: () => void;
  onClose: () => void;
}) {
  const {
    query,
    total,
    activeIndex,
    truncated = false,
    focusTick = 0,
    floating = false,
    arrowNav = false,
    preserveSpaces = false,
  } = props;
  const barRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const prevFocusRef = useRef<Element | null>(null);
  const restoreFocusRef = useRef(false);
  const onCloseRef = useRef(props.onClose);
  onCloseRef.current = props.onClose;
  const ime = useCompositionGuard();
  const boxed = floating || props.variant === "boxed";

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
    if (focusTick <= 0) return;
    inputRef.current?.focus({ preventScroll: true });
    inputRef.current?.select();
  }, [focusTick]);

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
      const activeSearch = document.activeElement?.closest(
        floating ? "[data-diff-search-bar]" : "[data-inline-search-bar]",
      );
      if (activeSearch && activeSearch !== bar) return false;
      if (hasBlockingOverlay(bar)) return false;
      closeWithRestore();
      return true;
    }, 1);
  }, [closeWithRestore, floating]);

  const hasQuery = preserveSpaces ? query.length > 0 : query.trim().length > 0;
  const safeTotal = Number.isFinite(total) && total > 0 ? Math.trunc(total) : 0;
  const rawActive = Number.isFinite(activeIndex) ? Math.trunc(activeIndex) : 0;
  const clampedActive = safeTotal > 0 ? Math.min(Math.max(0, rawActive), safeTotal - 1) : 0;
  const counter = !hasQuery
    ? ""
    : safeTotal === 0
      ? "0 / 0"
      : `${clampedActive + 1} / ${safeTotal}${truncated ? "+" : ""}`;

  return (
    <div
      ref={barRef}
      data-inline-search-bar={floating ? undefined : ""}
      data-diff-search-bar={floating ? "" : undefined}
      className={
        floating ? styles.floatBar : boxed ? `${styles.bar} ${styles.compact}` : styles.bar
      }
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
          value={query}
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
              if (safeTotal > 0) {
                if (e.shiftKey) props.onPrev();
                else props.onNext();
              }
            } else if (arrowNav && e.key === "ArrowDown") {
              e.preventDefault();
              if (safeTotal > 0) props.onNext();
            } else if (arrowNav && e.key === "ArrowUp") {
              e.preventDefault();
              if (safeTotal > 0) props.onPrev();
            }
          }}
        />
        {(props.clearable || floating) && query ? (
          <button
            type="button"
            className={styles.clear}
            aria-label={props.clearAriaLabel ?? "清空"}
            onClick={() => {
              props.onChange("");
              inputRef.current?.focus({ preventScroll: true });
            }}
          >
            <Icon name="x" size={floating ? 11 : 12} />
          </button>
        ) : null}
      </div>
      {props.meta ? <span className={styles.meta}>{props.meta}</span> : null}
      {counter ? (
        <span
          className={
            floating && safeTotal === 0 ? `${styles.count} ${styles.countZero}` : styles.count
          }
          title={truncated ? `仅统计前 ${safeTotal} 处匹配` : undefined}
        >
          {counter}
        </span>
      ) : null}
      <IconButton
        size="sm"
        title={props.prevTitle ?? "上一条匹配"}
        aria-label={props.prevAriaLabel}
        disabled={safeTotal === 0}
        onClick={props.onPrev}
      >
        <Icon name="up" size={13} />
      </IconButton>
      <IconButton
        size="sm"
        title={props.nextTitle ?? "下一条匹配"}
        aria-label={props.nextAriaLabel}
        disabled={safeTotal === 0}
        onClick={props.onNext}
      >
        <Icon name="down" size={13} />
      </IconButton>
      <IconButton
        size="sm"
        title={props.closeTitle ?? "关闭搜索"}
        aria-label={props.closeAriaLabel}
        onClick={closeWithRestore}
      >
        <Icon name="x" size={13} />
      </IconButton>
    </div>
  );
});
