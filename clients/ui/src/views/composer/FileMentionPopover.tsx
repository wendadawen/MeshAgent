// 输入框 `@` 文件提及弹层：复用 searchWorkspaceFiles，支持键盘方向键导航、Enter/Tab 插入与 Esc 关闭。

import { memo, useEffect, useRef, useState } from "react";
import type { FileSearchMatch } from "../../state/types";
import { searchWorkspaceFiles } from "../../state/workspace";
import styles from "./FileMentionPopover.module.css";

export interface MentionMatch {
  start: number;
  end: number;
  query: string;
}

const VALID_PREFIX_RE = /(?:^|[\s([{"'，。；：、,!！?？])$/;
const MENTION_DEBOUNCE_MS = 120;
const MAX_RESULTS = 8;

/** 解析光标前正在输入的 `@路径` 片段；忽略邮箱等中间带字符的 `@`。 */
export function detectAtMention(text: string, cursor: number): MentionMatch | null {
  if (cursor <= 0 || cursor > text.length) return null;
  const before = text.slice(0, cursor);
  const atIdx = before.lastIndexOf("@");
  if (atIdx < 0) return null;
  const query = before.slice(atIdx + 1);
  if (/\s/.test(query)) return null;
  const prefix = before.slice(0, atIdx);
  if (prefix.length > 0 && !VALID_PREFIX_RE.test(prefix)) return null;
  return { start: atIdx, end: cursor, query };
}

/** 用选中相对路径替换光标前的 `@query`，并在末尾补一个空格方便继续输入。 */
export function applyAtMention(
  text: string,
  mention: MentionMatch,
  path: string,
): { nextText: string; nextCursor: number } {
  const inserted = `@${path} `;
  const nextText = text.slice(0, mention.start) + inserted + text.slice(mention.end);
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

/** 轻量 Hook：驱动工作区 `@` 文件搜索与防抖，自动丢弃过期异步响应。 */
export function useFileMentionResults(
  sessionId: string,
  mention: MentionMatch | null,
  enabled: boolean,
) {
  const [matches, setMatches] = useState<FileSearchMatch[]>([]);
  const [loading, setLoading] = useState(false);
  const [activeIndex, setActiveIndex] = useState(0);
  const reqIdRef = useRef(0);
  const query = mention?.query ?? "";
  const active = Boolean(enabled && mention);

  useEffect(() => {
    if (!active) {
      reqIdRef.current += 1;
      setMatches([]);
      setLoading(false);
      setActiveIndex(0);
      return;
    }
    const reqId = (reqIdRef.current += 1);
    setLoading(true);
    const timer = window.setTimeout(() => {
      void searchWorkspaceFiles(sessionId, query)
        .then((res) => {
          if (reqIdRef.current !== reqId) return;
          setMatches(res.slice(0, MAX_RESULTS));
          setActiveIndex(0);
        })
        .catch(() => {
          if (reqIdRef.current !== reqId) return;
          setMatches([]);
          setActiveIndex(0);
        })
        .finally(() => {
          if (reqIdRef.current === reqId) setLoading(false);
        });
    }, MENTION_DEBOUNCE_MS);
    return () => window.clearTimeout(timer);
  }, [active, sessionId, query]);

  return { matches, loading, activeIndex, setActiveIndex };
}

function splitPath(path: string): { name: string; dir: string } {
  const slash = path.lastIndexOf("/");
  if (slash < 0) return { name: path, dir: "" };
  return { name: path.slice(slash + 1), dir: path.slice(0, slash) };
}

export const FileMentionPopover = memo(function FileMentionPopover(props: {
  query: string;
  matches: FileSearchMatch[];
  loading: boolean;
  activeIndex: number;
  onHoverIndex: (idx: number) => void;
  onSelect: (path: string) => void;
}) {
  const { query, matches, loading, activeIndex, onHoverIndex, onSelect } = props;
  const listRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    const el = listRef.current?.children[activeIndex];
    if (el instanceof HTMLElement) {
      el.scrollIntoView?.({ block: "nearest" });
    }
  }, [activeIndex]);

  return (
    <div
      className={styles.popover}
      role="listbox"
      aria-label="提及工作区文件"
      data-file-mention="true"
    >
      <div className={styles.head}>
        <span className={styles.title}>@{query || "文件"}</span>
        <span className={styles.hint}>↑↓ 选择 · Enter 插入</span>
      </div>
      {loading && matches.length === 0 ? (
        <div className={styles.empty}>搜索中…</div>
      ) : matches.length === 0 ? (
        <div className={styles.empty}>未找到匹配文件</div>
      ) : (
        <div ref={listRef} className={styles.list}>
          {matches.map((match, idx) => {
            const { name, dir } = splitPath(match.path);
            const selected = idx === activeIndex;
            return (
              <button
                key={`${match.path}:${match.line ?? ""}`}
                type="button"
                role="option"
                aria-selected={selected}
                className={selected ? `${styles.row} ${styles.rowActive}` : styles.row}
                onMouseEnter={() => onHoverIndex(idx)}
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => onSelect(match.path)}
              >
                <span className={styles.name}>{name}</span>
                {dir ? <span className={styles.dir}>{dir}</span> : null}
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
});
