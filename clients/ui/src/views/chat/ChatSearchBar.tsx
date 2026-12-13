// 对话页内搜索栏与时间线条目文本匹配工具（支持多词匹配、上下跳转与快捷键）。

import { useEffect, useRef } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { isComposing } from "../../components/keys";
import { assistantReplyText } from "../../state/timelineHelpers";
import type { Entry } from "../../state/types";
import styles from "./ChatView.module.css";

/** 抽取单条时间线条目的可检索文本（覆盖用户消息、正文、思考、工具入出参、审批/提问与错误）。 */
export function entrySearchText(entry: Entry): string {
  switch (entry.kind) {
    case "user":
      return entry.text;
    case "note":
      return entry.text;
    case "error":
      return entry.error.detail;
    case "turn": {
      const chunks: string[] = [];
      for (const p of entry.parts) {
        if (p.kind === "text") {
          chunks.push(assistantReplyText(p.text, entry.state === "live"));
        } else if (p.kind === "think" || p.kind === "steer") {
          chunks.push(p.text);
        } else if (p.kind === "tool") {
          chunks.push(p.name, p.input);
          if (p.output) chunks.push(p.output);
        } else if (p.kind === "approval") {
          chunks.push(p.tool, p.command);
          if (p.reason) chunks.push(p.reason);
        } else if (p.kind === "question") {
          for (const item of p.items) chunks.push(item.prompt);
          if (p.answer) chunks.push(p.answer);
        }
      }
      if (entry.error?.detail) chunks.push(entry.error.detail);
      return chunks.join("\n");
    }
  }
}

export function findMatchingEntryKeys(entries: Entry[], query: string): string[] {
  const tokens = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (tokens.length === 0) return [];
  const keys: string[] = [];
  for (const entry of entries) {
    const hay = entrySearchText(entry).toLowerCase();
    if (tokens.every((t) => hay.includes(t))) keys.push(entry.key);
  }
  return keys;
}

export function ChatSearchBar(props: {
  query: string;
  matchCount: number;
  activeIndex: number;
  onChange: (next: string) => void;
  onPrev: () => void;
  onNext: () => void;
  onClose: () => void;
}) {
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    inputRef.current?.focus();
    inputRef.current?.select();
  }, []);

  const hasQuery = props.query.trim().length > 0;
  const counter = !hasQuery
    ? ""
    : props.matchCount === 0
      ? "0 / 0"
      : `${props.activeIndex + 1} / ${props.matchCount}`;

  return (
    <div className={styles.searchBar}>
      <Icon name="search" size={14} className={styles.searchIco} />
      <input
        ref={inputRef}
        value={props.query}
        placeholder="搜索当前会话消息与工具输出…"
        aria-label="搜索当前会话"
        onChange={(e) => props.onChange(e.target.value)}
        onKeyDown={(e) => {
          if (isComposing(e)) return;
          if (e.key === "Escape") {
            e.preventDefault();
            e.stopPropagation();
            props.onClose();
          } else if (e.key === "Enter") {
            e.preventDefault();
            if (e.shiftKey) props.onPrev();
            else props.onNext();
          }
        }}
      />
      {counter ? <span className={styles.searchCount}>{counter}</span> : null}
      <IconButton
        size="sm"
        title="上一条匹配"
        disabled={props.matchCount === 0}
        onClick={props.onPrev}
      >
        <Icon name="up" size={13} />
      </IconButton>
      <IconButton
        size="sm"
        title="下一条匹配"
        disabled={props.matchCount === 0}
        onClick={props.onNext}
      >
        <Icon name="down" size={13} />
      </IconButton>
      <IconButton size="sm" title="关闭搜索" onClick={props.onClose}>
        <Icon name="x" size={13} />
      </IconButton>
    </div>
  );
}
