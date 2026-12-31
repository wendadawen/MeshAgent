// 通用轻量过滤输入框与多关键词日志行过滤工具。

import type { KeyboardEvent, ReactNode, RefObject } from "react";
import { Icon } from "./Icon";
import { useCompositionGuard } from "./keys";
import layout from "./layout.module.css";
import styles from "./SearchControls.module.css";

interface FilteredLogResult {
  active: boolean;
  text: string;
  matched: number;
  total: number;
}

/** 按空白分隔的多关键词（大小写不敏感）过滤多行日志文本。 */
export function filterLogLines(content: string, query: string): FilteredLogResult {
  const tokens = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (tokens.length === 0 || !content) {
    return { active: false, text: content, matched: 0, total: 0 };
  }
  const lines = content.split("\n");
  const kept = lines.filter((line) => {
    const lower = line.toLowerCase();
    return tokens.every((tok) => lower.includes(tok));
  });
  return { active: true, text: kept.join("\n"), matched: kept.length, total: lines.length };
}

export function FilterInput(props: {
  value: string;
  onChange: (next: string) => void;
  placeholder: string;
  ariaLabel?: string;
  clearLabel?: string;
  variant?: "box" | "compact" | "bar";
  grow?: boolean;
  className?: string;
  inputRef?: RefObject<HTMLInputElement | null>;
  trailing?: ReactNode;
  onKeyDown?: (e: KeyboardEvent<HTMLInputElement>) => void;
}) {
  const ime = useCompositionGuard();
  const variant = props.variant ?? "box";
  const iconSize = variant === "compact" ? 12 : 13;
  const cls = [
    styles.wrap,
    variant === "compact"
      ? styles.filterCompact
      : variant === "bar"
        ? styles.filterBar
        : styles.box,
    props.grow ? styles.grow : "",
    props.className ?? "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div className={cls}>
      <Icon name="search" size={iconSize} />
      <input
        ref={props.inputRef}
        type="text"
        value={props.value}
        placeholder={props.placeholder}
        aria-label={props.ariaLabel}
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
          props.onKeyDown?.(e);
          if (e.defaultPrevented) return;
          if (e.key === "Escape" && props.value) {
            if (
              document.querySelector(
                '[data-mesh-popover], [data-ss-pop], [role="menu"], [role="listbox"]',
              )
            ) {
              return;
            }
            e.preventDefault();
            e.stopPropagation();
            props.onChange("");
          }
        }}
      />
      {props.trailing ? (
        props.trailing
      ) : props.value ? (
        <button
          type="button"
          className={layout.clearIconBtn}
          aria-label={props.clearLabel ?? "清空"}
          onClick={() => {
            props.onChange("");
            props.inputRef?.current?.focus({ preventScroll: true });
          }}
        >
          <Icon name="x" size={variant === "compact" ? 11 : 12} />
        </button>
      ) : null}
    </div>
  );
}
