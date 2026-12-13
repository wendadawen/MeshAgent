// 通用轻量过滤输入框、多关键词日志行过滤与字节数格式化工具。

import type { KeyboardEvent, ReactNode, RefObject } from "react";
import { Icon } from "../../components/Icon";
import { isComposing } from "../../components/keys";
import styles from "./FilterInput.module.css";

export interface FilteredLogResult {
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

/** 格式化文件与日志字节数（B / KB / MB）。 */
export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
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
  const variant = props.variant ?? "box";
  const iconSize = variant === "compact" ? 12 : 13;
  const cls = [
    styles.wrap,
    variant === "compact" ? styles.compact : variant === "bar" ? styles.bar : styles.box,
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
        onKeyDown={(e) => {
          props.onKeyDown?.(e);
          if (e.defaultPrevented || isComposing(e)) return;
          if (e.key === "Escape" && props.value) {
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
          className={styles.clear}
          aria-label={props.clearLabel ?? "清空"}
          onClick={() => {
            props.onChange("");
            props.inputRef?.current?.focus();
          }}
        >
          <Icon name="x" size={variant === "compact" ? 11 : 12} />
        </button>
      ) : null}
    </div>
  );
}
