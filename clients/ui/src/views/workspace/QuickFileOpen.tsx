// 全局模糊快开文件弹层（Mod+P）：空词展示最近打开标签与根目录文件，输入后防抖搜索，共享 CommandPalette 弹层内核。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { CommandPalette } from "../../components/CommandPalette";
import { Icon } from "../../components/Icon";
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
  const [rootEntries, setRootEntries] = useState<FileEntry[]>([]);
  const [rootLoading, setRootLoading] = useState(false);
  const [partial, setPartial] = useState(false);
  const [matches, setMatches] = useState<FileSearchMatch[]>([]);
  const [resultQuery, setResultQuery] = useState("");
  const [searching, setSearching] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);

  const pickedRef = useRef(false);
  const searchTimerRef = useRef<number | null>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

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
    setMatches([]);
    setResultQuery("");
    setSearching(false);
    setLoadFailed(false);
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
          setMatches(res.matches);
          setPartial(res.truncated);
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

  useModalBack(finishClose, open);

  const isLoadingList = trimmed ? searching || resultQuery !== trimmed : rootLoading;
  const emptyText = loadFailed
    ? "读取工作区文件失败"
    : isLoadingList
      ? trimmed
        ? "正在搜索文件…"
        : "正在读取文件…"
      : trimmed
        ? partial
          ? "未搜完，请缩小范围"
          : "没有匹配的文件或内容"
        : "暂无可打开的文件";

  return (
    <CommandPalette
      open={open}
      query={query}
      onQueryChange={setQuery}
      onClose={finishClose}
      dialogLabel={trimmed && partial ? "快速打开文件（部分结果）" : "快速打开文件"}
      inputLabel="搜索文件"
      inputPlaceholder="搜索文件或内容…"
      listboxLabel="文件结果列表"
      items={items}
      getItemKey={(item) => item.key}
      getItemDataAttrs={(item) => ({ "data-file-path": item.path })}
      getDivider={(item, _idx, prev) =>
        item.section !== prev?.section ? SECTION_LABEL[item.section] : null
      }
      onPick={pickItem}
      emptyText={emptyText}
      footerHint={isLoadingList ? (trimmed ? "正在搜索文件…" : "正在读取根目录…") : null}
      wide
      supportHomeEnd
      resetSignal={`${hubId ?? ""}\0${sessionId ?? ""}`}
      shouldRestoreFocus={() => !pickedRef.current}
      renderItem={(item) => {
        const snippet = item.preview?.trim() ?? "";
        return (
          <>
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
            {item.line != null ? <span className={styles.lineTag}>L{item.line}</span> : null}
          </>
        );
      }}
    />
  );
}
