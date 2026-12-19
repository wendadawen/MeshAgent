// 工作区「文件」标签页：VS Code 风格目录树（Git 状态着色/冒泡、忽略置灰、单子目录合并、隐藏文件切换、缩进引导线与路径引用）。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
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
import { EditorOpenMenu } from "./EditorOpenMenu";
import { FileContextMenu, type FileContextMenuState } from "./FileContextMenu";
import { FilePreviewPane } from "./filePreview";
import {
  filterVisibleEntries,
  findTreeEntry,
  formatFileMention,
  pruneRecordByPrefix,
  pruneTreeToKeys,
  runWithConcurrency,
} from "./filesTreeHelpers";
import { FilterInput } from "./FilterInput";
import { useSymbolIcons } from "./symbolIcons";
import styles from "./FilesTab.module.css";

interface PreviewEntry {
  file: FileContent;
  line?: number;
  endLine?: number;
  gitStatus?: string;
  gitPath?: string;
  gitStaged?: boolean;
  initialDiff?: boolean;
}

const MAX_DIRTY_AUTO_DEPTH = 4;
const MAX_DIRTY_AUTO_FETCH = 20;
const MAX_COMPACT_EXPAND_HOPS = 5;
const REFRESH_CONCURRENCY = 4;

/** 外壳按 Hub、会话与工作目录设 key，切换会话或绑定 Worktree 切换 cwd 时由 React 卸载重挂，天然丢弃旧目录树与在途请求。 */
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
  const [ctxMenu, setCtxMenu] = useState<FileContextMenuState | null>(null);
  const mountedRef = useRef(true);
  const dirReqRef = useRef<Map<string, number>>(new Map());
  const seqRef = useRef({ file: 0, search: 0, dirty: 0, chain: 0, refresh: 0 });
  const fileOpenRequest = useMesh((s) => s.fileOpenRequest);
  const filterRef = useRef({ dirtyOnly, showHidden });
  filterRef.current = { dirtyOnly, showHidden };

  const isAlive = useCallback(
    (epoch: number) =>
      mountedRef.current && isHubEpoch(epoch) && useMesh.getState().hubId === hubId,
    [hubId],
  );

  useEffect(() => {
    mountedRef.current = true;
    const seq = seqRef.current;
    return () => {
      mountedRef.current = false;
      dirReqRef.current.clear();
      seq.file += 1;
      seq.search += 1;
      seq.dirty += 1;
      seq.chain += 1;
      seq.refresh += 1;
    };
  }, []);

  const loadDir = useCallback(
    async (rel: string, opts?: { silentMissing?: boolean }): Promise<FileEntry[] | null> => {
      const epoch = currentHubEpoch();
      const seq = (dirReqRef.current.get(rel) ?? 0) + 1;
      dirReqRef.current.set(rel, seq);
      setLoadingDir((prev) => ({ ...prev, [rel]: true }));
      try {
        const res = await listWorkspaceFiles(session.id, rel || null);
        if (!isAlive(epoch) || dirReqRef.current.get(rel) !== seq) return null;
        setTree((prev) => ({ ...prev, [rel]: res.entries }));
        return res.entries;
      } catch (err) {
        if (isAlive(epoch) && dirReqRef.current.get(rel) === seq) {
          if (opts?.silentMissing && rel !== "" && toError(err).code === "path_not_found") {
            setExpanded((prev) => pruneRecordByPrefix(prev, rel));
            setTree((prev) => pruneRecordByPrefix(prev, rel));
          } else {
            reportError(err);
          }
        }
        return null;
      } finally {
        if (isAlive(epoch) && dirReqRef.current.get(rel) === seq) {
          setLoadingDir((prev) => ({ ...prev, [rel]: false }));
        }
      }
    },
    [session.id, isAlive],
  );

  const refreshOpenDirs = useCallback(() => {
    const epoch = currentHubEpoch();
    const refreshSeq = (seqRef.current.refresh += 1);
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
      () => isAlive(epoch) && seqRef.current.refresh === refreshSeq,
    );
  }, [isAlive, loadDir]);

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
    const epoch = currentHubEpoch();
    const runSeq = (seqRef.current.dirty += 1);
    try {
      const graph = await loadGitGraph(session.id, 1, null, null);
      if (!isAlive(epoch) || seqRef.current.dirty !== runSeq) return;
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
          () => isAlive(epoch) && seqRef.current.dirty === runSeq,
        );
        if (isAlive(epoch) && seqRef.current.dirty === runSeq) {
          setExpanded((prev) => {
            const missing = ordered.filter((p) => !prev[p]);
            if (missing.length === 0) return prev;
            const next = { ...prev };
            for (const p of missing) next[p] = true;
            return next;
          });
        }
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
      if (!isAlive(epoch) || seqRef.current.dirty !== runSeq) return;
      const cur = queue.shift();
      if (!cur) break;
      let entries: FileEntry[] | undefined = treeRef.current[cur.dir];
      if (!entries) {
        if (fetched >= MAX_DIRTY_AUTO_FETCH) continue;
        fetched += 1;
        const loaded = await loadDir(cur.dir);
        if (!isAlive(epoch) || seqRef.current.dirty !== runSeq) return;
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

    if (toExpand.length > 0 && isAlive(epoch) && seqRef.current.dirty === runSeq) {
      setExpanded((prev) => {
        const missing = toExpand.filter((p) => !prev[p]);
        if (missing.length === 0) return prev;
        const next = { ...prev };
        for (const p of missing) next[p] = true;
        return next;
      });
    }
  }, [isAlive, loadDir, session.id]);

  useEffect(() => {
    const q = query.trim();
    if (!q) {
      seqRef.current.search += 1;
      setMatches(null);
      setSearching(false);
      return;
    }
    const epoch = currentHubEpoch();
    const seq = (seqRef.current.search += 1);
    const timer = window.setTimeout(() => {
      if (!isAlive(epoch) || seqRef.current.search !== seq) return;
      setSearching(true);
      void searchWorkspaceFiles(session.id, q)
        .then((res) => {
          if (isAlive(epoch) && seqRef.current.search === seq) setMatches(res);
        })
        .catch((err) => {
          if (isAlive(epoch) && seqRef.current.search === seq) reportError(err);
        })
        .finally(() => {
          if (isAlive(epoch) && seqRef.current.search === seq) setSearching(false);
        });
    }, 220);
    return () => {
      window.clearTimeout(timer);
      seqRef.current.search += 1;
    };
  }, [query, session.id, isAlive]);

  const hasExpanded = useMemo(() => Object.values(expanded).some(Boolean), [expanded]);

  const expandSingleChain = useCallback(
    async (startPath: string, seq: number, ancestors: Set<string>) => {
      const epoch = currentHubEpoch();
      const visited = new Set<string>(ancestors);
      if (visited.has(startPath)) return;
      visited.add(startPath);
      let curPath = startPath;
      for (let hop = 0; hop < MAX_COMPACT_EXPAND_HOPS; hop += 1) {
        const entries = treeRef.current[curPath] ?? (await loadDir(curPath));
        if (!entries || !isAlive(epoch) || seqRef.current.chain !== seq) return;
        const visible = filterVisibleEntries(entries, filterRef.current);
        const only = visible.length === 1 ? visible[0] : undefined;
        if (!only || !only.is_dir || only.git_ignored || visited.has(only.path)) return;
        visited.add(only.path);
        setExpanded((prev) => (prev[only.path] ? prev : { ...prev, [only.path]: true }));
        curPath = only.path;
      }
      if (!treeRef.current[curPath] && isAlive(epoch) && seqRef.current.chain === seq) {
        await loadDir(curPath);
      }
    },
    [isAlive, loadDir],
  );

  const toggleDirChain = (chain: FileEntry[], ancestors: Set<string>) => {
    const head = chain[0];
    if (!head) return;
    const seq = (seqRef.current.chain += 1);
    if (expanded[head.path]) {
      setExpanded((prev) => {
        const next = { ...prev };
        for (const item of chain) next[item.path] = false;
        return next;
      });
      return;
    }
    setExpanded((prev) => ({ ...prev, [head.path]: true }));
    void expandSingleChain(head.path, seq, ancestors);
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
      },
    ) => {
      const epoch = currentHubEpoch();
      const seq = (seqRef.current.file += 1);
      setLoadingFile(true);
      try {
        const file = await readWorkspaceFile(session.id, rel);
        if (isAlive(epoch) && seqRef.current.file === seq) {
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
            initialDiff: opts?.initialDiff,
          });
        }
      } catch (err) {
        if (isAlive(epoch) && seqRef.current.file === seq) reportError(err);
      } finally {
        if (isAlive(epoch) && seqRef.current.file === seq) setLoadingFile(false);
      }
    },
    [session.id, isAlive],
  );

  useEffect(() => {
    if (!fileOpenRequest || fileOpenRequest.sessionId !== session.id) return;
    clearFileOpenRequest(fileOpenRequest.tick);
    void openFile(fileOpenRequest.path, {
      line: fileOpenRequest.line,
      endLine: fileOpenRequest.endLine,
      pushHistory: true,
    });
  }, [fileOpenRequest, session.id, openFile]);

  const handlePreviewBack = () => {
    seqRef.current.file += 1;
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
          key={`${preview.file.path}:${preview.line ?? 0}:${preview.endLine ?? 0}`}
          sessionId={session.id}
          file={preview.file}
          highlightLine={preview.line}
          highlightEndLine={preview.endLine}
          gitStatus={preview.gitStatus}
          gitPath={preview.gitPath}
          gitStaged={preview.gitStaged}
          initialDiff={preview.initialDiff}
          canStepBack={history.length > 0}
          active={active}
          onBack={handlePreviewBack}
          onRefresh={() =>
            void openFile(preview.file.path, {
              line: preview.line,
              endLine: preview.endLine,
              keepHistory: true,
            })
          }
        />
      ) : null}
      <div hidden={Boolean(preview)} className={styles.root}>
        <div className={styles.toolbar}>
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
                else seqRef.current.dirty += 1;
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
                seqRef.current.dirty += 1;
                seqRef.current.chain += 1;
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

        <div ref={listScrollRef} className={styles.list}>
          {loadingFile ? <div className={styles.empty}>正在读取文件…</div> : null}
          {searching ? (
            <div className={styles.empty}>正在搜索…</div>
          ) : matches ? (
            matches.length === 0 ? (
              <div className={styles.empty}>未找到匹配项</div>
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
                      <span className={styles.matchPathText}>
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
