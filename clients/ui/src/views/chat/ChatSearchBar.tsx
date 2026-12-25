// 对话页内搜索栏与时间线条目文本匹配工具（支持多词匹配、按 Part 缓存小写文本、流式 250ms 节流与快捷键）。

import { useEffect, useMemo, useRef, useState } from "react";
import { InlineSearchBar } from "../../components/InlineSearchBar";
import { assistantReplyText } from "../../state/timelineHelpers";
import type { Entry, Part, TurnEntry } from "../../state/types";

const SEARCH_STREAM_THROTTLE_MS = 250;
const EMPTY_MATCHED_KEYS: string[] = [];
const EMPTY_MATCHED_SET: ReadonlySet<string> = new Set();

function partSearchText(p: Part, live: boolean): string {
  switch (p.kind) {
    case "text":
      return assistantReplyText(p.text, live);
    case "think":
    case "steer":
      return p.text;
    case "tool":
      return p.output ? `${p.name}\n${p.input}\n${p.output}` : `${p.name}\n${p.input}`;
    case "approval":
      return p.reason ? `${p.tool}\n${p.command}\n${p.reason}` : `${p.tool}\n${p.command}`;
    case "question": {
      const prompts = p.items.map((item) => item.prompt);
      if (p.answer) prompts.push(p.answer);
      return prompts.join("\n");
    }
  }
}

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
      const live = entry.state === "live";
      const chunks: string[] = [];
      for (const p of entry.parts) {
        const text = partSearchText(p, live);
        if (text) chunks.push(text);
      }
      if (entry.error?.detail) chunks.push(entry.error.detail);
      return chunks.join("\n");
    }
  }
}

const partSearchCache = new WeakMap<Part, { live: boolean; lower: string }>();

function partSearchTextLower(part: Part, live: boolean): string {
  const cached = partSearchCache.get(part);
  if (cached && (part.kind !== "text" || cached.live === live)) {
    return cached.lower;
  }
  const lower = partSearchText(part, live).toLowerCase();
  partSearchCache.set(part, { live, lower });
  return lower;
}

const searchTextCache = new WeakMap<Entry, string>();

function entrySearchTextLower(entry: Entry): string {
  const cached = searchTextCache.get(entry);
  if (cached !== undefined) return cached;
  const lower = entrySearchText(entry).toLowerCase();
  searchTextCache.set(entry, lower);
  return lower;
}

function liveTurnMatchesTokens(entry: TurnEntry, tokens: readonly string[]): boolean {
  const errLower = entry.error?.detail ? entry.error.detail.toLowerCase() : "";
  for (const token of tokens) {
    let hit = errLower.length > 0 && errLower.includes(token);
    if (!hit) {
      for (const part of entry.parts) {
        if (partSearchTextLower(part, true).includes(token)) {
          hit = true;
          break;
        }
      }
    }
    if (!hit) return false;
  }
  return true;
}

export function findMatchingEntryKeys(entries: Entry[], query: string): string[] {
  const tokens = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (tokens.length === 0) return [];
  const keys: string[] = [];
  for (const entry of entries) {
    if (entry.kind === "turn" && entry.state === "live") {
      if (liveTurnMatchesTokens(entry, tokens)) keys.push(entry.key);
      continue;
    }
    const hay = entrySearchTextLower(entry);
    if (tokens.every((t) => hay.includes(t))) keys.push(entry.key);
  }
  return keys;
}

/** 对话页内搜索匹配结果：输入检索词立即响应，流式期间按 250ms 节流避免高频全量重扫。 */
export function useChatSearchMatches(
  entries: Entry[] | undefined,
  query: string,
  enabled: boolean,
): { matchedKeys: string[]; matchedSet: ReadonlySet<string> } {
  const lastEntry = entries?.[entries.length - 1];
  const streaming = Boolean(lastEntry && lastEntry.kind === "turn" && lastEntry.state === "live");
  const [throttledEntries, setThrottledEntries] = useState(entries);
  const lastRunAtRef = useRef(0);
  const timerRef = useRef<number | null>(null);
  const prevQueryRef = useRef(query);

  useEffect(() => {
    const clearTimer = () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    };
    if (!enabled) {
      clearTimer();
      setThrottledEntries(undefined);
      prevQueryRef.current = query;
      return;
    }
    const queryChanged = prevQueryRef.current !== query;
    prevQueryRef.current = query;
    const now = Date.now();
    const elapsed = now - lastRunAtRef.current;
    if (!streaming || queryChanged || elapsed >= SEARCH_STREAM_THROTTLE_MS) {
      clearTimer();
      lastRunAtRef.current = now;
      setThrottledEntries(entries);
      return;
    }
    clearTimer();
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      lastRunAtRef.current = Date.now();
      setThrottledEntries(entries);
    }, SEARCH_STREAM_THROTTLE_MS - elapsed);
    return clearTimer;
  }, [entries, query, enabled, streaming]);

  const prevMatchRef = useRef<{ keys: string[]; set: ReadonlySet<string> }>({
    keys: EMPTY_MATCHED_KEYS,
    set: EMPTY_MATCHED_SET,
  });

  return useMemo(() => {
    const nextKeys =
      enabled && throttledEntries ? findMatchingEntryKeys(throttledEntries, query) : [];
    const prev = prevMatchRef.current;
    if (
      prev.keys.length === nextKeys.length &&
      prev.keys.every((key, idx) => key === nextKeys[idx])
    ) {
      return { matchedKeys: prev.keys, matchedSet: prev.set };
    }
    const nextSet = nextKeys.length > 0 ? new Set(nextKeys) : EMPTY_MATCHED_SET;
    prevMatchRef.current = { keys: nextKeys, set: nextSet };
    return { matchedKeys: nextKeys, matchedSet: nextSet };
  }, [enabled, throttledEntries, query]);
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
  return (
    <InlineSearchBar
      query={props.query}
      total={props.matchCount}
      activeIndex={props.activeIndex}
      placeholder="搜索当前会话消息与工具输出…"
      inputAriaLabel="搜索当前会话"
      onChange={props.onChange}
      onPrev={props.onPrev}
      onNext={props.onNext}
      onClose={props.onClose}
    />
  );
}
