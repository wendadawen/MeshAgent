// 文件预览内搜索条：按关键词检索文本行号，支持上下跳转与键盘快捷键。

import { useEffect, useRef } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { isComposing } from "../../components/keys";
import styles from "./FilesTab.module.css";

/** 返回包含关键词（不区分大小写）的 1-based 行号列表。 */
export function findMatchingLineNumbers(lines: readonly string[], query: string): number[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return [];
  const raw = query.toLowerCase();
  const hits: number[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    if ((lines[i] ?? "").toLowerCase().includes(raw)) {
      hits.push(i + 1);
    }
  }
  return hits;
}

export function FileSearchBar(props: {
  query: string;
  onQueryChange: (next: string) => void;
  total: number;
  activeIndex: number;
  onPrev: () => void;
  onNext: () => void;
  onClose: () => void;
}) {
  const inputRef = useRef<HTMLInputElement | null>(null);
  const { query, total, activeIndex } = props;

  useEffect(() => {
    inputRef.current?.focus();
    inputRef.current?.select();
  }, []);

  const hasQuery = query.trim().length > 0;
  const counter = hasQuery ? (total > 0 ? `${activeIndex + 1} / ${total}` : "0 / 0") : "";

  return (
    <div className={styles.previewSearch} role="search" aria-label="文件内搜索">
      <div className={styles.search}>
        <Icon name="search" size={13} />
        <input
          ref={inputRef}
          type="text"
          value={query}
          placeholder="在文件内查找…"
          aria-label="在文件内查找"
          onChange={(e) => props.onQueryChange(e.target.value)}
          onKeyDown={(e) => {
            if (isComposing(e)) return;
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopPropagation();
              props.onClose();
            } else if (e.key === "Enter") {
              e.preventDefault();
              if (total > 0) {
                if (e.shiftKey) props.onPrev();
                else props.onNext();
              }
            }
          }}
        />
        {query ? (
          <button
            type="button"
            className={styles.clearBtn}
            aria-label="清空"
            onClick={() => {
              props.onQueryChange("");
              inputRef.current?.focus();
            }}
          >
            <Icon name="x" size={12} />
          </button>
        ) : null}
      </div>
      {counter ? <span className={styles.searchCount}>{counter}</span> : null}
      <IconButton
        size="sm"
        title="上一处（Shift+Enter）"
        disabled={total === 0}
        onClick={props.onPrev}
      >
        <Icon name="up" size={13} />
      </IconButton>
      <IconButton size="sm" title="下一处（Enter）" disabled={total === 0} onClick={props.onNext}>
        <Icon name="down" size={13} />
      </IconButton>
      <IconButton size="sm" title="关闭搜索（Esc）" onClick={props.onClose}>
        <Icon name="x" size={13} />
      </IconButton>
    </div>
  );
}
