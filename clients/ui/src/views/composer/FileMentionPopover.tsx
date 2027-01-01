// 输入框 `@` 文件提及弹层：复用 searchWorkspaceFiles，支持键盘导航、视口钳位防遮挡与防旧查询误选。

import { memo, useEffect, useLayoutEffect, useRef, useState } from "react";
import { capabilities, currentHubEpoch, isHubEpoch } from "../../state/connection";
import { useMesh } from "../../state/store";
import type { FileSearchMatch } from "../../state/types";
import { searchWorkspaceFiles } from "../../state/workspace";
import styles from "./FileMentionPopover.module.css";

export interface MentionMatch {
  start: number;
  end: number;
  query: string;
}

const VALID_PREFIX_RE =
  /(?:^|[\s([{"'（【《「『“‘—，。；：、,!！?？\u4e00-\u9fff\u3040-\u30ff\uac00-\ud7af])$/;
const TOKEN_TAIL_PUNCT_RE = /[\s"'）】》」『”’，。；：、,!！?？]/;
const BIDI_DISPLAY_RE = /[\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;
const safeDisplayText = (s: string): string => s.replace(BIDI_DISPLAY_RE, "");
const MENTION_DEBOUNCE_MS = 120;
const MAX_RESULTS = 8;
const EMPTY_MATCHES: FileSearchMatch[] = [];

export function mentionOptionId(listboxId: string, index: number): string {
  return `${listboxId}-opt-${index}`;
}

/** 解析光标前正在输入的 `@路径` 片段；忽略邮箱等中间带字符的 `@`，支持含 `/` 与空格的路径。 */
export function detectAtMention(text: string, cursor: number): MentionMatch | null {
  if (cursor <= 0 || cursor > text.length) return null;
  const before = text.slice(0, cursor);
  const atIdx = before.lastIndexOf("@");
  if (atIdx < 0) return null;
  const query = before.slice(atIdx + 1);
  if (/[\r\n\t]/.test(query)) return null;
  if (/\s/.test(query)) {
    const looksLikeSpacedPath = query.includes("/") && query.length <= 120 && !query.endsWith("  ");
    if (!looksLikeSpacedPath) return null;
  }
  const prefix = before.slice(0, atIdx);
  if (prefix.length > 0 && !VALID_PREFIX_RE.test(prefix)) return null;
  return { start: atIdx, end: cursor, query };
}

/** 用选中相对路径替换光标处的 `@query`（成对保留 `[a+b]`/`foo(bar)` 括号，不留断尾），并在末尾补空格。 */
export function applyAtMention(
  text: string,
  mention: MentionMatch,
  path: string,
): { nextText: string; nextCursor: number } {
  let parenDepth = 0;
  let bracketDepth = 0;
  for (let i = mention.start + 1; i < mention.end; i += 1) {
    const ch = text[i];
    if (ch === "(") parenDepth += 1;
    else if (ch === ")" && parenDepth > 0) parenDepth -= 1;
    else if (ch === "[") bracketDepth += 1;
    else if (ch === "]" && bracketDepth > 0) bracketDepth -= 1;
  }
  let replaceEnd = mention.end;
  while (replaceEnd < text.length) {
    const ch = text[replaceEnd]!;
    if (ch === "(") {
      parenDepth += 1;
      replaceEnd += 1;
      continue;
    }
    if (ch === "[") {
      bracketDepth += 1;
      replaceEnd += 1;
      continue;
    }
    if (ch === ")") {
      if (parenDepth > 0) {
        parenDepth -= 1;
        replaceEnd += 1;
        continue;
      }
      break;
    }
    if (ch === "]") {
      if (bracketDepth > 0) {
        bracketDepth -= 1;
        replaceEnd += 1;
        continue;
      }
      break;
    }
    if (TOKEN_TAIL_PUNCT_RE.test(ch)) break;
    replaceEnd += 1;
  }
  const inserted = `@${path} `;
  const nextText = text.slice(0, mention.start) + inserted + text.slice(replaceEnd);
  return { nextText, nextCursor: mention.start + inserted.length };
}

/** 处理 `@` 提及弹层开启时的方向键与 Enter/Tab 选择，返回 true 表示事件已消费。 */
export function handleMentionKeyDown(
  e: {
    key: string;
    shiftKey?: boolean;
    metaKey: boolean;
    ctrlKey: boolean;
    altKey: boolean;
    preventDefault: () => void;
  },
  matches: readonly FileSearchMatch[],
  activeIndex: number,
  setActiveIndex: (fn: (idx: number) => number) => void,
  onPick: (path: string) => void,
): boolean {
  if (e.key === "ArrowDown" && matches.length > 0) {
    e.preventDefault();
    setActiveIndex((idx) => (idx + 1) % matches.length);
    return true;
  }
  if (e.key === "ArrowUp" && matches.length > 0) {
    e.preventDefault();
    setActiveIndex((idx) => (idx - 1 + matches.length) % matches.length);
    return true;
  }
  if (
    (e.key === "Enter" || e.key === "Tab") &&
    !e.shiftKey &&
    !e.metaKey &&
    !e.ctrlKey &&
    !e.altKey
  ) {
    const picked = matches[activeIndex];
    if (picked) {
      e.preventDefault();
      onPick(picked.path);
      return true;
    }
  }
  return false;
}

/** 按 path 去重工作区检索结果（优先保留无行号的文件名命中），避免出现多条同名候选。 */
function dedupeMentionMatches(items: readonly FileSearchMatch[]): FileSearchMatch[] {
  const byPath = new Map<string, FileSearchMatch>();
  for (const item of items) {
    const prev = byPath.get(item.path);
    if (!prev || (prev.line !== undefined && item.line === undefined)) {
      byPath.set(item.path, item);
    }
  }
  return Array.from(byPath.values()).slice(0, MAX_RESULTS);
}

/** 轻量 Hook：驱动工作区 `@` 文件搜索与防抖；校验 query/sessionId/hubId 防切会话泄露旧结果。 */
export function useFileMentionResults(
  sessionId: string,
  mention: MentionMatch | null,
  enabled: boolean,
) {
  const hubId = useMesh((s) => s.hubId);
  const [state, setState] = useState<{
    matches: FileSearchMatch[];
    partial?: boolean;
    resultQuery: string | null;
    resultSessionId: string | null;
    resultHubId: string | null;
    loading: boolean;
  }>({
    matches: EMPTY_MATCHES,
    resultQuery: null,
    resultSessionId: null,
    resultHubId: null,
    loading: false,
  });
  const [activeIndex, setActiveIndex] = useState(0);
  const reqIdRef = useRef(0);
  const query = mention?.query ?? "";
  const active = Boolean(enabled && mention);

  useEffect(() => {
    const reqId = (reqIdRef.current += 1);
    if (!active) {
      setState({
        matches: EMPTY_MATCHES,
        resultQuery: null,
        resultSessionId: null,
        resultHubId: null,
        loading: false,
      });
      setActiveIndex(0);
      return () => {
        reqIdRef.current += 1;
      };
    }
    const epoch = currentHubEpoch();
    const expectedHub = hubId;
    setState({
      matches: EMPTY_MATCHES,
      resultQuery: null,
      resultSessionId: sessionId,
      resultHubId: expectedHub,
      loading: true,
    });
    setActiveIndex(0);
    const timer = window.setTimeout(() => {
      void searchWorkspaceFiles(sessionId, query)
        .then((res) => {
          if (
            reqIdRef.current !== reqId ||
            !isHubEpoch(epoch) ||
            useMesh.getState().hubId !== expectedHub
          ) {
            return;
          }
          setState({
            matches: dedupeMentionMatches(res.matches),
            partial: res.truncated,
            resultQuery: query,
            resultSessionId: sessionId,
            resultHubId: expectedHub,
            loading: false,
          });
          setActiveIndex(0);
        })
        .catch(() => {
          if (
            reqIdRef.current !== reqId ||
            !isHubEpoch(epoch) ||
            useMesh.getState().hubId !== expectedHub
          ) {
            return;
          }
          setState({
            matches: EMPTY_MATCHES,
            resultQuery: query,
            resultSessionId: sessionId,
            resultHubId: expectedHub,
            loading: false,
          });
          setActiveIndex(0);
        });
    }, MENTION_DEBOUNCE_MS);
    return () => {
      reqIdRef.current += 1;
      window.clearTimeout(timer);
    };
  }, [active, sessionId, query, hubId]);

  const fresh =
    active &&
    state.resultQuery === query &&
    state.resultSessionId === sessionId &&
    state.resultHubId === hubId;
  return {
    partial: fresh && state.partial,
    matches: fresh ? state.matches : EMPTY_MATCHES,
    resultQuery: fresh ? state.resultQuery : null,
    loading: active && state.loading,
    activeIndex: fresh ? activeIndex : 0,
    setActiveIndex,
  };
}

function splitPath(path: string): { name: string; dir: string } {
  const slash = path.lastIndexOf("/");
  if (slash < 0) return { name: path, dir: "" };
  return { name: path.slice(slash + 1), dir: path.slice(0, slash) };
}

export const FileMentionPopover = memo(function FileMentionPopover(props: {
  partial?: boolean;
  listboxId?: string;
  query: string;
  matches: FileSearchMatch[];
  loading: boolean;
  activeIndex: number;
  onHoverIndex: (idx: number) => void;
  onSelect: (path: string) => void;
  onDismiss?: () => void;
  onInteractStart?: () => void;
}) {
  const {
    listboxId = "file-mention-listbox",
    query,
    matches,
    loading,
    activeIndex,
    onHoverIndex,
    onSelect,
    onDismiss,
    onInteractStart,
  } = props;
  const popRef = useRef<HTMLDivElement | null>(null);
  const listRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    const list = listRef.current;
    const el = list?.children[activeIndex];
    if (!list || !(el instanceof HTMLElement)) return;
    const listRect = list.getBoundingClientRect();
    const elRect = el.getBoundingClientRect();
    if (listRect.height <= 0 || elRect.height <= 0) return;
    if (elRect.top < listRect.top) {
      list.scrollTop -= listRect.top - elRect.top;
    } else if (elRect.bottom > listRect.bottom) {
      list.scrollTop += elRect.bottom - listRect.bottom;
    }
  }, [activeIndex]);

  // 按输入框与顶栏（及搜索栏）之间的可用可视高度动态钳位弹层上限，避免软键盘态被 TopBar 压盖。
  useLayoutEffect(() => {
    const pop = popRef.current;
    if (!pop) return;
    const parent = pop.parentElement;
    if (!parent) return;
    const clampHeight = () => {
      const parentRect = parent.getBoundingClientRect();
      if (parentRect.top <= 0 && parentRect.height <= 0) return;
      const vpTop = window.visualViewport?.offsetTop ?? 0;
      const chatSection = pop.closest("section");
      const headerRect = chatSection?.querySelector("header")?.getBoundingClientRect();
      const searchRect = chatSection?.querySelector('[role="search"]')?.getBoundingClientRect();
      const measuredTop = Math.max(
        headerRect && headerRect.height > 0 ? headerRect.bottom : 0,
        searchRect && searchRect.height > 0 ? searchRect.bottom : 0,
      );
      const topBarVar = parseFloat(
        window.getComputedStyle(document.documentElement).getPropertyValue("--top-h"),
      );
      const fallbackTopBar = Number.isFinite(topBarVar) && topBarVar > 0 ? topBarVar : 52;
      const safeTop = Math.max(vpTop, measuredTop > 0 ? measuredTop : vpTop + fallbackTopBar);
      const availAbove = Math.max(0, Math.floor(parentRect.top - safeTop - 12));
      const maxH = `${Math.min(260, availAbove)}px`;
      pop.style.setProperty("--mention-max-h", maxH);
      listRef.current?.style.setProperty("--mention-max-h", maxH);
    };
    clampHeight();
    let ro: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(clampHeight);
      ro.observe(parent);
    }
    window.addEventListener("resize", clampHeight);
    window.visualViewport?.addEventListener("resize", clampHeight);
    window.visualViewport?.addEventListener("scroll", clampHeight);
    return () => {
      ro?.disconnect();
      window.removeEventListener("resize", clampHeight);
      window.visualViewport?.removeEventListener("resize", clampHeight);
      window.visualViewport?.removeEventListener("scroll", clampHeight);
    };
  }, [matches.length]);

  const hasKeyboard = capabilities().hasHardwareKeyboard;
  return (
    <div
      ref={popRef}
      tabIndex={-1}
      className={styles.popover}
      data-file-mention="true"
      onPointerDownCapture={onInteractStart}
      onTouchStartCapture={onInteractStart}
      onPointerDown={(e) => {
        // 桌面端点击弹层头部/空白/选项均保持输入框焦点；触屏与列表原生滚动条不阻断默认行为。
        if (e.pointerType === "touch") return;
        const listEl = listRef.current;
        if (listEl && e.target === listEl) {
          const rect = listEl.getBoundingClientRect();
          if (e.clientX >= rect.left + listEl.clientWidth) return;
        }
        e.preventDefault();
      }}
      onBlur={(e) => {
        const next = e.relatedTarget;
        if (
          next instanceof Element &&
          (e.currentTarget.contains(next) || next.tagName === "TEXTAREA")
        ) {
          return;
        }
        onDismiss?.();
      }}
    >
      <div className={styles.head}>
        <span className={styles.title}>@{safeDisplayText(query) || "文件"}</span>
        {hasKeyboard ? <span className={styles.hint}>↑↓ 选择 · Enter 插入</span> : null}
      </div>
      {loading && matches.length === 0 ? (
        <div className={styles.empty}>搜索中…</div>
      ) : matches.length === 0 ? (
        <div className={styles.empty}>
          {props.partial ? "未搜完，请缩小范围" : "未找到匹配文件"}
        </div>
      ) : (
        <div
          ref={listRef}
          id={listboxId}
          role="listbox"
          aria-label="提及工作区文件"
          className={styles.list}
        >
          {matches.map((match, idx) => {
            const { name, dir } = splitPath(match.path);
            const displayName = safeDisplayText(name);
            const displayDir = safeDisplayText(dir);
            const displayPath = safeDisplayText(match.path);
            const displayPreview = match.preview ? safeDisplayText(match.preview) : "";
            const selected = idx === activeIndex;
            const titleText =
              match.line !== undefined
                ? `${displayPath}:${match.line}${displayPreview ? ` — ${displayPreview}` : ""}`
                : displayPath;
            return (
              <button
                key={`${match.path}:${match.line ?? ""}`}
                id={mentionOptionId(listboxId, idx)}
                type="button"
                role="option"
                aria-selected={selected}
                title={titleText}
                className={selected ? `${styles.row} ${styles.rowActive}` : styles.row}
                onMouseEnter={() => onHoverIndex(idx)}
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => onSelect(match.path)}
              >
                <bdi className={styles.name}>{displayName}</bdi>
                {match.line !== undefined ? (
                  <span className={styles.dir}>:{match.line}</span>
                ) : null}
                {displayDir ? <bdi className={styles.dir}>{displayDir}</bdi> : null}
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
});
