// 全局模糊快开文件弹层（Mod+P）：空词展示最近打开标签与根目录文件，输入后防抖搜索文件名/路径/内容，完整兼容键盘与中文输入法。

import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Icon } from "../../components/Icon";
import { useCompositionGuard } from "../../components/keys";
import {
  registerEscapeHandler,
  useFocusTrap,
  useOverlayVisualViewport,
} from "../../components/overlays";
import { baseName, safeBidiText } from "../../lib/format";
import type { FileEntry, FileSearchMatch } from "../../protocol";
import { makeCodeReaderScopeKey, useCodeReader } from "../../state/codeReader";
import { useMesh } from "../../state/store";
import { openWorkspaceFile } from "../../state/ui";
import { listWorkspaceFiles, searchWorkspaceFiles } from "../../state/workspace";
import { useHubSlotGuard, useModalBack } from "../hooks";
import styles from "./QuickFileOpen.module.css";

interface QuickFileItem {
  key: string;
  path: string;
  name: string;
  dir: string;
  line: number | null;
  preview: string | null;
  section: "recent" | "root" | "file" | "content";
}

const SEARCH_DEBOUNCE_MS = 140;

const SECTION_LABEL: Record<QuickFileItem["section"], string> = {
  recent: "最近打开",
  root: "工作区根目录",
  file: "文件",
  content: "内容命中",
};

function dirOf(path: string): string {
  const idx = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  return idx > 0 ? path.slice(0, idx) : "";
}

function rankSearchMatch(match: FileSearchMatch, qLower: string): number {
  if (match.line != null) return 3;
  const name = baseName(match.path).toLowerCase();
  if (name === qLower) return 0;
  if (name.includes(qLower)) return 1;
  return 2;
}

export function QuickFileOpen(props: {
  open: boolean;
  sessionId: string | null;
  hubId: string | null;
  onClose: () => void;
}) {
  const { open, sessionId, hubId, onClose } = props;
  const [query, setQuery] = useState("");
  const [activeIdx, setActiveIdx] = useState(0);
  const [rootEntries, setRootEntries] = useState<FileEntry[]>([]);
  const [rootLoading, setRootLoading] = useState(false);
  const [matches, setMatches] = useState<FileSearchMatch[]>([]);
  const [resultQuery, setResultQuery] = useState("");
  const [searching, setSearching] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);

  const ovlRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const backdropDownRef = useRef(false);
  const pickedRef = useRef(false);
  const searchTimerRef = useRef<number | null>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  const listboxId = useId();
  const ime = useCompositionGuard();
  const guard = useHubSlotGuard<"root" | "search">(hubId);
  const scopeKey = sessionId ? makeCodeReaderScopeKey(hubId, sessionId) : "";
  const recentTabs = useCodeReader((s) => (scopeKey ? s.scopes[scopeKey]?.tabs : undefined));
  const trimmed = query.trim();

  const clearSearchTimer = useCallback(() => {
    if (searchTimerRef.current !== null) {
      window.clearTimeout(searchTimerRef.current);
      searchTimerRef.current = null;
    }
  }, []);

  useEffect(() => {
    setRootEntries([]);
    setMatches([]);
    setResultQuery("");
    setActiveIdx(0);
    setLoadFailed(false);
  }, [hubId, sessionId]);

  useEffect(() => {
    if (!open) {
      clearSearchTimer();
      guard.invalidate("root");
      guard.invalidate("search");
      return;
    }
    pickedRef.current = false;
    setQuery("");
    setActiveIdx(0);
    setMatches([]);
    setResultQuery("");
    setSearching(false);
    setLoadFailed(false);
    const raf = window.requestAnimationFrame(() =>
      inputRef.current?.focus({ preventScroll: true }),
    );
    const unregEsc = registerEscapeHandler(() => {
      onCloseRef.current();
      return true;
    }, 3);
    return () => {
      window.cancelAnimationFrame(raf);
      unregEsc();
    };
  }, [open, hubId, sessionId, clearSearchTimer, guard]);

  // 打开且搜索词为空时拉取工作区根目录文件。
  useEffect(() => {
    if (!open || !sessionId || trimmed) {
      guard.invalidate("root");
      setRootLoading(false);
      return;
    }
    if (useMesh.getState().connection.state !== "connected") {
      setRootEntries([]);
      setRootLoading(false);
      return;
    }
    const alive = guard.begin("root");
    setRootLoading(true);
    setLoadFailed(false);
    void listWorkspaceFiles(sessionId, null)
      .then((res) => {
        if (!alive()) return;
        setRootEntries(res.entries.filter((entry) => !entry.is_dir));
      })
      .catch(() => {
        if (!alive()) return;
        setRootEntries([]);
        setLoadFailed(true);
      })
      .finally(() => {
        if (alive()) setRootLoading(false);
      });
    return () => {
      guard.invalidate("root");
    };
  }, [open, sessionId, trimmed, guard]);

  // 输入关键词后防抖 140ms 调用后端搜索。
  useEffect(() => {
    clearSearchTimer();
    if (!open || !sessionId || !trimmed) {
      guard.invalidate("search");
      setSearching(false);
      setMatches([]);
      setResultQuery("");
      return;
    }
    if (useMesh.getState().connection.state !== "connected") {
      setSearching(false);
      setMatches([]);
      setResultQuery(trimmed);
      return;
    }
    setSearching(true);
    setLoadFailed(false);
    searchTimerRef.current = window.setTimeout(() => {
      searchTimerRef.current = null;
      const alive = guard.begin("search");
      void searchWorkspaceFiles(sessionId, trimmed)
        .then((res) => {
          if (!alive()) return;
          setMatches(res);
          setResultQuery(trimmed);
        })
        .catch(() => {
          if (!alive()) return;
          setMatches([]);
          setResultQuery(trimmed);
          setLoadFailed(true);
        })
        .finally(() => {
          if (alive()) setSearching(false);
        });
    }, SEARCH_DEBOUNCE_MS);
    return () => {
      clearSearchTimer();
      guard.invalidate("search");
    };
  }, [open, sessionId, trimmed, clearSearchTimer, guard]);

  const items = useMemo<QuickFileItem[]>(() => {
    if (!open || !sessionId) return [];
    if (!trimmed) {
      const sortedRecent = [...(recentTabs ?? [])].sort((a, b) => b.lastOpenedAt - a.lastOpenedAt);
      const seen = new Set<string>();
      const out: QuickFileItem[] = [];
      for (const tab of sortedRecent) {
        if (seen.has(tab.path)) continue;
        seen.add(tab.path);
        out.push({
          key: `recent:${tab.path}`,
          path: tab.path,
          name: baseName(tab.path),
          dir: dirOf(tab.path),
          line: null,
          preview: null,
          section: "recent",
        });
      }
      for (const entry of rootEntries) {
        if (entry.is_dir || seen.has(entry.path)) continue;
        seen.add(entry.path);
        out.push({
          key: `root:${entry.path}`,
          path: entry.path,
          name: baseName(entry.path),
          dir: dirOf(entry.path),
          line: null,
          preview: null,
          section: "root",
        });
      }
      return out;
    }

    if (resultQuery !== trimmed) return [];
    const qLower = trimmed.toLowerCase();
    const sorted = matches
      .map((match, idx) => ({ match, idx, rank: rankSearchMatch(match, qLower) }))
      .sort((a, b) => a.rank - b.rank || a.idx - b.idx);
    return sorted.map(({ match, idx }) => ({
      key:
        match.line == null ? `file:${match.path}:${idx}` : `hit:${match.path}:${match.line}:${idx}`,
      path: match.path,
      name: baseName(match.path),
      dir: dirOf(match.path),
      line: match.line ?? null,
      preview: match.preview ?? null,
      section: match.line == null ? "file" : "content",
    }));
  }, [open, sessionId, trimmed, recentTabs, rootEntries, matches, resultQuery]);

  const safeIdx = items.length > 0 ? Math.min(activeIdx, items.length - 1) : 0;

  useEffect(() => {
    setActiveIdx((prev) => {
      const clamped = items.length > 0 ? Math.min(prev, items.length - 1) : 0;
      return clamped === prev ? prev : clamped;
    });
  }, [items.length]);

  const finishClose = useCallback(() => {
    onCloseRef.current();
  }, []);

  const pickItem = useCallback(
    (item: QuickFileItem) => {
      if (!sessionId) return;
      pickedRef.current = true;
      openWorkspaceFile(sessionId, item.path, item.line ?? undefined);
      onCloseRef.current();
    },
    [sessionId],
  );

  useOverlayVisualViewport(ovlRef, open);
  useFocusTrap(panelRef, open, () => !pickedRef.current);
  useModalBack(finishClose, open);

  useEffect(() => {
    if (!open || !listRef.current) return;
    const el = listRef.current.querySelector<HTMLElement>(`[data-idx="${safeIdx}"]`);
    el?.scrollIntoView?.({ block: "nearest" });
  }, [open, safeIdx]);

  if (!open) return null;

  const isLoadingList = trimmed ? searching || resultQuery !== trimmed : rootLoading;
  const emptyText = loadFailed
    ? "读取工作区文件失败"
    : isLoadingList
      ? trimmed
        ? "正在搜索文件…"
        : "正在读取文件…"
      : trimmed
        ? "没有匹配的文件或内容"
        : "暂无可打开的文件";

  return createPortal(
    <div
      ref={ovlRef}
      className={styles.ovl}
      onPointerDown={(e) => {
        backdropDownRef.current = e.target === e.currentTarget;
      }}
      onPointerCancel={() => {
        backdropDownRef.current = false;
      }}
      onClick={(e) => {
        const fromBackdrop = backdropDownRef.current;
        backdropDownRef.current = false;
        if (fromBackdrop && e.target === e.currentTarget) finishClose();
      }}
    >
      <div
        ref={panelRef}
        tabIndex={-1}
        className={styles.panel}
        role="dialog"
        aria-modal="true"
        aria-label="快速打开文件"
      >
        <div className={styles.inputWrap}>
          <Icon name="search" size={16} />
          <input
            ref={inputRef}
            role="combobox"
            aria-expanded={true}
            aria-controls={listboxId}
            aria-autocomplete="list"
            aria-activedescendant={items[safeIdx] ? `${listboxId}-opt-${safeIdx}` : undefined}
            className={styles.input}
            value={query}
            placeholder="输入文件名、路径或内容关键词…"
            autoComplete="off"
            aria-label="搜索文件"
            onChange={(e) => {
              setQuery(e.target.value);
              setActiveIdx(0);
            }}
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
              if (e.key === "ArrowDown") {
                e.preventDefault();
                if (items.length > 0) {
                  setActiveIdx((i) => (Math.min(i, items.length - 1) + 1) % items.length);
                }
              } else if (e.key === "ArrowUp") {
                e.preventDefault();
                if (items.length > 0) {
                  setActiveIdx(
                    (i) => (Math.min(i, items.length - 1) - 1 + items.length) % items.length,
                  );
                }
              } else if (e.key === "Home") {
                e.preventDefault();
                if (items.length > 0) setActiveIdx(0);
              } else if (e.key === "End") {
                e.preventDefault();
                if (items.length > 0) setActiveIdx(items.length - 1);
              } else if (e.key === "Enter") {
                e.preventDefault();
                const target = items[safeIdx];
                if (target) pickItem(target);
              }
            }}
          />
          <span className={styles.hint}>Esc</span>
        </div>
        <div
          id={listboxId}
          ref={listRef}
          className={styles.list}
          role="listbox"
          aria-label="文件结果列表"
        >
          {items.length === 0 ? (
            <div className={styles.empty}>{emptyText}</div>
          ) : (
            items.map((item, idx) => {
              const selected = idx === safeIdx;
              const prevSection = idx > 0 ? items[idx - 1]?.section : null;
              const showDivider = item.section !== prevSection;
              const snippet = item.preview?.trim() ?? "";
              return (
                <div key={item.key}>
                  {showDivider ? (
                    <div className={styles.sec}>{SECTION_LABEL[item.section]}</div>
                  ) : null}
                  <button
                    id={`${listboxId}-opt-${idx}`}
                    type="button"
                    role="option"
                    tabIndex={-1}
                    aria-selected={selected}
                    data-idx={idx}
                    data-file-path={item.path}
                    className={selected ? `${styles.item} ${styles.itemActive}` : styles.item}
                    onMouseEnter={() => setActiveIdx(idx)}
                    onClick={() => pickItem(item)}
                  >
                    <span className={styles.iconWrap}>
                      <Icon name={item.section === "recent" ? "clock" : "file"} size={14} />
                    </span>
                    <span className={styles.body}>
                      <span className={styles.rowTop}>
                        <span className={styles.name}>
                          <bdi>{safeBidiText(item.name)}</bdi>
                        </span>
                        {item.dir ? (
                          <span className={styles.dir} title={item.dir}>
                            <bdi>{safeBidiText(item.dir)}</bdi>
                          </span>
                        ) : null}
                      </span>
                      {snippet ? (
                        <span className={styles.preview} title={snippet}>
                          <bdi>{safeBidiText(snippet)}</bdi>
                        </span>
                      ) : null}
                    </span>
                    {item.line != null ? (
                      <span className={styles.lineTag}>L{item.line}</span>
                    ) : null}
                  </button>
                </div>
              );
            })
          )}
          {isLoadingList && items.length > 0 ? (
            <div className={styles.sec}>{trimmed ? "正在搜索文件…" : "正在读取根目录…"}</div>
          ) : null}
        </div>
      </div>
    </div>,
    document.body,
  );
}
