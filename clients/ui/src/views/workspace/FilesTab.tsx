// 工作区「文件」标签页：VS Code 风格目录树（Git 状态着色/冒泡、忽略置灰、单子目录合并、隐藏文件切换、缩进引导线与路径引用）。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { reportError, toError } from "../../state/errors";
import { FileTree } from "./FileTree";
import { toast, useMesh } from "../../state/store";
import type { FileContent, FileEntry, FileSearchMatch, Session } from "../../state/types";
import { copyText, clearFileOpenRequest, insertToComposer } from "../../state/ui";
import {
  listWorkspaceFiles,
  loadGitGraph,
  readWorkspaceFile,
  searchWorkspaceFiles,
} from "../../state/workspace";
import { useHubSlotGuard } from "../hooks";
import { EditorOpenMenu } from "./EditorOpenMenu";
import { FileContextMenu, type FileContextMenuState } from "./FileContextMenu";
import { FilePreviewPane } from "./filePreview";
import {
  ancestorDirPaths,
  expandToTargetDir,
  filterVisibleEntries,
  findTreeEntry,
  formatFileMention,
  markDirsExpanded,
  pruneRecordByPrefix,
  pruneTreeToKeys,
  runWithConcurrency,
  useSymbolIcons,
} from "./filesTreeHelpers";
import { FilterInput } from "./FilterInput";
import layout from "../../components/layout.module.css";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

interface PreviewEntry {
  file: FileContent;
  line?: number;
  endLine?: number;
  gitStatus?: string;
  gitPath?: string;
  gitStaged?: boolean;
  initialDiff?: boolean;
  fallbackDiff?: string;
  jumpTick?: number;
}

const MAX_DIRTY_AUTO_DEPTH = 4;
const MAX_DIRTY_AUTO_FETCH = 20;
const MAX_COMPACT_EXPAND_HOPS = 5;
const REFRESH_CONCURRENCY = 4;

/** 外壳按 Hub、会话与工作目录设 key，切换会话或目录变更时由 React 卸载重挂，天然丢弃旧目录树与在途请求。 */
export function FilesTab(props: { session: Session; active?: boolean }) {
  const hubId = useMesh((s) => s.hubId);
  return (
    <FilesPane
      key={`${hubId ?? ""}\0${props.session.id}\0${props.session.cwd ?? ""}`}
      session={props.session}
      hubId={hubId}
      active={props.active ?? true}
    />
  );
}

function FilesPane(props: { session: Session; hubId: string | null; active: boolean }) {
  const { session, hubId, active } = props;
  const icons = useSymbolIcons();
  const listScrollRef = useRef<HTMLDivElement | null>(null);
  const connected = useMesh((s) => s.connection.state === "connected");
  const [tree, setTree] = useState<Record<string, FileEntry[]>>({});
  const treeRef = useRef(tree);
  treeRef.current = tree;
  const [expanded, setExpanded] = useState<Record<string, boolean>>({});
  const expandedRef = useRef(expanded);
  expandedRef.current = expanded;
  const [dirtyOnly, setDirtyOnly] = useState(false);
  const [showHidden, setShowHidden] = useState(true);
  const [loadingDir, setLoadingDir] = useState<Record<string, boolean>>({});
  const [query, setQuery] = useState("");
  const [matches, setMatches] = useState<FileSearchMatch[] | null>(null);
  const [searching, setSearching] = useState(false);
  const [preview, setPreview] = useState<PreviewEntry | null>(null);
  const [history, setHistory] = useState<PreviewEntry[]>([]);
  const [loadingFile, setLoadingFile] = useState(false);
  const [focusDir, setFocusDir] = useState<{ path: string; tick: number } | null>(null);
  const focusTickRef = useRef(0);
  const focusTimerRef = useRef<number | null>(null);
  const [ctxMenu, setCtxMenu] = useState<FileContextMenuState | null>(null);
  const guard = useHubSlotGuard(hubId);
  const fileOpenRequest = useMesh((s) => s.fileOpenRequest);
  const filterRef = useRef({ dirtyOnly, showHidden });
  filterRef.current = { dirtyOnly, showHidden };

  const clearFocusDir = useCallback(() => {
    if (focusTimerRef.current !== null) {
      window.clearTimeout(focusTimerRef.current);
      focusTimerRef.current = null;
    }
    setFocusDir(null);
  }, []);

  useEffect(() => clearFocusDir, [clearFocusDir]);

  const loadDir = useCallback(
    async (rel: string, opts?: { silentMissing?: boolean }): Promise<FileEntry[] | null> => {
      const alive = guard.begin(`dir:${rel}`);
      setLoadingDir((prev) => ({ ...prev, [rel]: true }));
      try {
        const res = await listWorkspaceFiles(session.id, rel || null);
        if (!alive()) return null;
        setTree((prev) => ({ ...prev, [rel]: res.entries }));
        return res.entries;
      } catch (err) {
        if (alive()) {
          if (opts?.silentMissing && rel !== "" && toError(err).code === "path_not_found") {
            setExpanded((prev) => pruneRecordByPrefix(prev, rel));
            setTree((prev) => pruneRecordByPrefix(prev, rel));
          } else {
            reportError(err);
          }
        }
        return null;
      } finally {
        if (alive()) setLoadingDir((prev) => ({ ...prev, [rel]: false }));
      }
    },
    [session.id, guard],
  );

  const refreshOpenDirs = useCallback(() => {
    const alive = guard.begin("refresh");
    const openDirs = Object.entries(expandedRef.current)
      .filter(([dir, open]) => dir !== "" && open)
      .map(([dir]) => dir);
    // 同步清理非展开目录的旧缓存，避免后续再次展开时展示过期文件或 Git 状态。
    setTree((prev) => pruneTreeToKeys(prev, new Set(["", ...openDirs])));
    runWithConcurrency(
      ["", ...openDirs],
      REFRESH_CONCURRENCY,
      async (dir) => {
        if (dir !== "" && !expandedRef.current[dir]) return;
        await loadDir(dir, { silentMissing: dir !== "" });
      },
      alive,
    );
  }, [guard, loadDir]);

  useEffect(() => {
    if (connected) refreshOpenDirs();
  }, [refreshOpenDirs, connected]);

  // 订阅 store 实时状态（绕过 Workspace Panel memo 对 session.status 的隔离），回合结束时静默刷新文件树。
  const liveStatus = useMesh(
    (s) => s.sessions.find((x) => x.id === session.id)?.status ?? session.status,
  );
  const isSessionBusy = liveStatus === "running" || liveStatus === "waiting_approval";
  const prevBusyRef = useRef(isSessionBusy);
  useEffect(() => {
    const wasBusy = prevBusyRef.current;
    prevBusyRef.current = isSessionBusy;
    if (wasBusy && !isSessionBusy && connected) refreshOpenDirs();
  }, [isSessionBusy, connected, refreshOpenDirs]);

  // 开启「仅看改动」时优先直接消费后端 dirty_dirs 一次性展开全部嵌套脏目录（零 4 层上限）；非 Git 目录回落有界 BFS。
  const expandDirtyDirs = useCallback(async () => {
    const alive = guard.begin("dirty");
    try {
      const graph = await loadGitGraph(session.id, 1, null, null);
      if (!alive()) return;
      const rootEntries = treeRef.current[""];
      const topDirtySet = rootEntries
        ? new Set(rootEntries.filter((e) => e.is_dir && e.git_status).map((e) => e.path))
        : null;
      const dirtyDirs = (graph.dirty_dirs ?? []).filter((dir) => {
        if (!topDirtySet) return true;
        const top = dir.split("/")[0] ?? dir;
        return topDirtySet.has(top);
      });
      if (dirtyDirs.length > 0 && (!topDirtySet || dirtyDirs.length >= topDirtySet.size)) {
        const ordered = [...dirtyDirs].sort(
          (a, b) => a.split("/").length - b.split("/").length || a.localeCompare(b),
        );
        await runWithConcurrency(
          ordered,
          REFRESH_CONCURRENCY,
          async (dir) => {
            if (!treeRef.current[dir]) await loadDir(dir, { silentMissing: true });
          },
          alive,
        );
        if (alive()) setExpanded((prev) => markDirsExpanded(prev, ordered));
        return;
      }
    } catch {
      // 非 Git 仓库时静默回退至有界 BFS
    }
    let fetched = 0;
    const queue: Array<{ dir: string; depth: number }> = [{ dir: "", depth: 0 }];
    const visited = new Set<string>([""]);
    const toExpand: string[] = [];

    while (queue.length > 0) {
      if (!alive()) return;
      const cur = queue.shift();
      if (!cur) break;
      let entries: FileEntry[] | undefined = treeRef.current[cur.dir];
      if (!entries) {
        if (fetched >= MAX_DIRTY_AUTO_FETCH) continue;
        fetched += 1;
        const loaded = await loadDir(cur.dir);
        if (!alive()) return;
        if (!loaded) continue;
        entries = loaded;
      }
      if (cur.dir !== "") toExpand.push(cur.dir);
      if (cur.depth >= MAX_DIRTY_AUTO_DEPTH) continue;
      for (const entry of entries) {
        if (entry.is_dir && entry.git_status && !visited.has(entry.path)) {
          visited.add(entry.path);
          queue.push({ dir: entry.path, depth: cur.depth + 1 });
        }
      }
    }

    if (toExpand.length > 0 && alive()) setExpanded((prev) => markDirsExpanded(prev, toExpand));
  }, [guard, loadDir, session.id]);

  useEffect(() => {
    const q = query.trim();
    if (!q) {
      guard.invalidate("search");
      setMatches(null);
      setSearching(false);
      return;
    }
    const alive = guard.begin("search");
    const timer = window.setTimeout(() => {
      if (!alive()) return;
      setSearching(true);
      void searchWorkspaceFiles(session.id, q)
        .then((res) => {
          if (alive()) setMatches(res);
        })
        .catch((err) => {
          if (alive()) reportError(err);
        })
        .finally(() => {
          if (alive()) setSearching(false);
        });
    }, 220);
    return () => {
      window.clearTimeout(timer);
      guard.invalidate("search");
    };
  }, [query, session.id, guard]);

  const hasExpanded = useMemo(() => Object.values(expanded).some(Boolean), [expanded]);

  const expandSingleChain = useCallback(
    async (startPath: string, alive: () => boolean, ancestors: Set<string>) => {
      const visited = new Set<string>(ancestors);
      if (visited.has(startPath)) return;
      visited.add(startPath);
      let curPath = startPath;
      for (let hop = 0; hop < MAX_COMPACT_EXPAND_HOPS; hop += 1) {
        const entries = treeRef.current[curPath] ?? (await loadDir(curPath));
        if (!entries || !alive()) return;
        const visible = filterVisibleEntries(entries, filterRef.current);
        const only = visible.length === 1 ? visible[0] : undefined;
        if (!only || !only.is_dir || only.git_ignored || visited.has(only.path)) return;
        visited.add(only.path);
        setExpanded((prev) => (prev[only.path] ? prev : { ...prev, [only.path]: true }));
        curPath = only.path;
      }
      if (!treeRef.current[curPath] && alive()) await loadDir(curPath);
    },
    [loadDir],
  );

  const toggleDirChain = (chain: FileEntry[], ancestors: Set<string>) => {
    const head = chain[0];
    if (!head) return;
    clearFocusDir();
    const alive = guard.begin("chain");
    if (expanded[head.path]) {
      setExpanded((prev) => {
        const next = { ...prev };
        for (const item of chain) next[item.path] = false;
        return next;
      });
      return;
    }
    setExpanded((prev) => ({ ...prev, [head.path]: true }));
    void expandSingleChain(head.path, alive, ancestors);
  };

  const handleInsertRef = (path: string) => {
    insertToComposer(session.id, formatFileMention(path));
    toast("已插入路径到输入框", "check");
  };

  const previewRef = useRef<PreviewEntry | null>(null);
  previewRef.current = preview;

  const openFile = useCallback(
    async (
      rel: string,
      opts?: {
        line?: number;
        endLine?: number;
        pushHistory?: boolean;
        keepHistory?: boolean;
        entry?: FileEntry;
        initialDiff?: boolean;
        fallbackDiff?: string;
        jumpTick?: number;
      },
    ) => {
      const alive = guard.begin("file");
      clearFocusDir();
      setLoadingFile(true);
      try {
        const file = await readWorkspaceFile(session.id, rel);
        if (alive()) {
          const prev = previewRef.current;
          if (opts?.pushHistory && prev && prev.file.path !== file.path) {
            setHistory((stack) => [...stack.slice(-19), prev]);
          } else if (!opts?.pushHistory && !opts?.keepHistory) {
            setHistory([]);
          }
          const meta = opts?.entry ?? findTreeEntry(treeRef.current, file.path);
          const samePrev = opts?.keepHistory && prev?.file.path === file.path ? prev : null;
          setPreview({
            file,
            line: opts?.line,
            endLine: opts?.endLine,
            gitStatus: meta ? meta.git_status : samePrev?.gitStatus,
            gitPath: meta ? meta.git_path : samePrev?.gitPath,
            gitStaged: meta ? meta.git_staged : samePrev?.gitStaged,
            initialDiff: opts?.initialDiff ?? samePrev?.initialDiff,
            fallbackDiff: opts?.fallbackDiff ?? samePrev?.fallbackDiff,
            jumpTick: opts?.jumpTick,
          });
        }
      } catch (err) {
        if (alive()) reportError(err);
      } finally {
        if (alive()) setLoadingFile(false);
      }
    },
    [session.id, guard, clearFocusDir],
  );

  const revealDir = useCallback(
    async (dirPath: string) => {
      const chainDirs = ancestorDirPaths(dirPath);
      const target = chainDirs[chainDirs.length - 1];
      if (!target) return;
      const alive = guard.begin("reveal");
      guard.invalidate("file");
      guard.invalidate("search");
      guard.invalidate("dirty");
      guard.invalidate("chain");
      clearFocusDir();
      setPreview(null);
      setHistory([]);
      setLoadingFile(false);
      setQuery("");
      setMatches(null);
      setSearching(false);
      setDirtyOnly(false);
      if (target.split("/").some((part) => part.startsWith("."))) setShowHidden(true);
      const tick = (focusTickRef.current += 1);
      setExpanded((prev) => expandToTargetDir(prev, chainDirs));
      setFocusDir({ path: target, tick });

      const missing = ["", ...chainDirs].filter((dir) => !treeRef.current[dir]);
      if (missing.length > 0) {
        await runWithConcurrency(
          missing,
          REFRESH_CONCURRENCY,
          async (dir) => {
            await loadDir(dir);
          },
          alive,
        );
      }
      if (!alive()) return;
      focusTimerRef.current = window.setTimeout(() => {
        focusTimerRef.current = null;
        setFocusDir((prev) => (prev?.tick === tick ? null : prev));
      }, 2400);
    },
    [guard, loadDir, clearFocusDir],
  );

  useEffect(() => {
    if (!fileOpenRequest || fileOpenRequest.sessionId !== session.id) return;
    clearFileOpenRequest(fileOpenRequest.tick);
    if (fileOpenRequest.kind === "dir") {
      void revealDir(fileOpenRequest.path);
      return;
    }
    void openFile(fileOpenRequest.path, {
      line: fileOpenRequest.line,
      endLine: fileOpenRequest.endLine,
      initialDiff: fileOpenRequest.initialDiff,
      fallbackDiff: fileOpenRequest.fallbackDiff,
      jumpTick: fileOpenRequest.tick,
      pushHistory: true,
    });
  }, [fileOpenRequest, session.id, openFile, revealDir]);

  const handlePreviewBack = () => {
    guard.invalidate("file");
    setLoadingFile(false);
    if (history.length === 0) {
      setPreview(null);
      return;
    }
    const prev = history[history.length - 1] ?? null;
    setHistory((stack) => stack.slice(0, -1));
    setPreview(prev);
  };

  const filter = useMemo(() => ({ dirtyOnly, showHidden }), [dirtyOnly, showHidden]);

  const handleOpenEntry = useCallback(
    (entry: FileEntry) => {
      void openFile(entry.path, { entry });
    },
    [openFile],
  );

  return (
    <>
      {preview ? (
        <FilePreviewPane
          key={`${preview.file.path}:${Boolean(preview.initialDiff)}`}
          sessionId={session.id}
          file={preview.file}
          highlightLine={preview.line}
          highlightEndLine={preview.endLine}
          gitStatus={preview.gitStatus}
          gitPath={preview.gitPath}
          gitStaged={preview.gitStaged}
          initialDiff={preview.initialDiff}
          fallbackDiff={preview.fallbackDiff}
          jumpTick={preview.jumpTick}
          canStepBack={history.length > 0}
          active={active}
          onBack={handlePreviewBack}
          onSelectDir={(dir) => void revealDir(dir)}
          onRefresh={() =>
            void openFile(preview.file.path, {
              line: preview.line,
              endLine: preview.endLine,
              keepHistory: true,
            })
          }
        />
      ) : null}
      <div hidden={Boolean(preview)} className={chrome.root}>
        <div className={chrome.paneHeader}>
          <FilterInput
            grow
            value={query}
            placeholder="搜索文件或内容…"
            clearLabel="清空搜索"
            onChange={setQuery}
          />
          {session.cwd ? (
            <IconButton
              active={dirtyOnly}
              aria-pressed={dirtyOnly}
              title={dirtyOnly ? "显示全部文件" : "仅看 Git 改动"}
              onClick={() => {
                const next = !dirtyOnly;
                setDirtyOnly(next);
                if (next) void expandDirtyDirs();
                else guard.invalidate("dirty");
              }}
            >
              <Icon name="branch" size={14} />
            </IconButton>
          ) : null}
          <IconButton
            active={!showHidden}
            aria-pressed={!showHidden}
            title={showHidden ? "隐藏点文件" : "显示隐藏文件"}
            onClick={() => setShowHidden((v) => !v)}
          >
            <Icon name={showHidden ? "eye" : "eyeOff"} size={14} />
          </IconButton>
          {hasExpanded && !matches ? (
            <IconButton
              title="折叠全部目录"
              onClick={() => {
                clearFocusDir();
                guard.invalidate("dirty");
                guard.invalidate("chain");
                setExpanded({});
              }}
            >
              <Icon name="collapseAll" size={14} />
            </IconButton>
          ) : null}
          {!preview ? <EditorOpenMenu sessionId={session.id} /> : null}
          <IconButton title="刷新目录" onClick={refreshOpenDirs}>
            <Icon name="refresh" size={14} />
          </IconButton>
        </div>

        <div ref={listScrollRef} className={`${chrome.paneList} ${styles.list}`}>
          {loadingFile ? <div className={chrome.paneEmpty}>正在读取文件…</div> : null}
          {searching ? (
            <div className={chrome.paneEmpty}>正在搜索…</div>
          ) : matches ? (
            matches.length === 0 ? (
              <div className={chrome.paneEmpty}>未找到匹配项</div>
            ) : (
              matches.map((m, i) => {
                const known = findTreeEntry(tree, m.path);
                return (
                  <button
                    key={`${m.path}-${m.line ?? 0}-${i}`}
                    type="button"
                    className={styles.matchRow}
                    onClick={() =>
                      void openFile(m.path, { line: m.line ?? undefined, entry: known })
                    }
                  >
                    <span className={styles.matchPath}>
                      <span className={styles.fileIco}>
                        {icons ? (
                          <icons.FileIcon
                            fileName={m.path.split("/").pop() ?? m.path}
                            autoAssign
                            width={14}
                            height={14}
                          />
                        ) : null}
                      </span>
                      <span className={layout.truncate}>
                        {m.path}
                        {m.line ? `:L${m.line}` : ""}
                      </span>
                      {known?.git_status ? (
                        <span className={styles.gitBadge} data-git={known.git_status}>
                          {known.git_status}
                        </span>
                      ) : null}
                    </span>
                    {m.preview ? <span className={styles.matchPreview}>{m.preview}</span> : null}
                  </button>
                );
              })
            )
          ) : (
            <FileTree
              tree={tree}
              expanded={expanded}
              loadingDir={loadingDir}
              filter={filter}
              visible={!preview}
              focusDir={focusDir}
              scrollRef={listScrollRef}
              onToggle={toggleDirChain}
              onOpen={handleOpenEntry}
              onInsert={handleInsertRef}
              onContextMenu={(entry, x, y) => setCtxMenu({ entry, x, y })}
            />
          )}
        </div>
        {ctxMenu ? (
          <FileContextMenu
            menu={ctxMenu}
            onClose={() => setCtxMenu(null)}
            onCopyPath={(p) => void copyText(p, "已复制相对路径")}
            onInsertRef={handleInsertRef}
            onViewDiff={(entry) => void openFile(entry.path, { entry, initialDiff: true })}
          />
        ) : null}
      </div>
    </>
  );
}
