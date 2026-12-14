// 工作区「文件」标签页：VS Code 风格目录树（Git 状态着色/冒泡、忽略置灰、单子目录合并、隐藏文件切换、缩进引导线与路径引用）。

import { DefaultFolderOpenedIcon, FileIcon, FolderIcon } from "@react-symbols/icons/utils";
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { reportError, toError } from "../../state/errors";
import { formatBytes } from "../../state/format";
import { toast, useMesh } from "../../state/store";
import type { FileContent, FileEntry, FileSearchMatch, Session } from "../../state/types";
import { clearFileOpenRequest, insertToComposer } from "../../state/ui";
import { listWorkspaceFiles, readWorkspaceFile, searchWorkspaceFiles } from "../../state/workspace";
import { EditorOpenMenu } from "./EditorOpenMenu";
import { FilePreviewPane } from "./filePreview";
import {
  filterVisibleEntries,
  findTreeEntry,
  formatFileMention,
  gitStatusTitle,
  pruneRecordByPrefix,
  pruneTreeToKeys,
  resolveCompactFolderChain,
  runWithConcurrency,
} from "./filesTreeHelpers";
import { FilterInput } from "./FilterInput";
import styles from "./FilesTab.module.css";

interface PreviewEntry {
  file: FileContent;
  line?: number;
  endLine?: number;
  gitStatus?: string;
  gitPath?: string;
  gitStaged?: boolean;
}

const MAX_DIRTY_AUTO_DEPTH = 4;
const MAX_DIRTY_AUTO_FETCH = 20;
const MAX_COMPACT_EXPAND_HOPS = 5;
const REFRESH_CONCURRENCY = 4;

/** 外壳按 Hub 与会话设 key，切换时由 React 卸载重挂，天然丢弃跨作用域预览与在途请求。 */
export function FilesTab(props: { session: Session }) {
  const hubId = useMesh((s) => s.hubId);
  return (
    <FilesPane key={`${hubId ?? ""}\0${props.session.id}`} session={props.session} hubId={hubId} />
  );
}

function FilesPane(props: { session: Session; hubId: string | null }) {
  const { session, hubId } = props;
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

  // 开启「仅看改动」时按有界深度自动展开含改动的文件夹，仅在确认或真实拉取子项后再标记展开。
  const expandDirtyDirs = useCallback(async () => {
    const epoch = currentHubEpoch();
    const runSeq = (seqRef.current.dirty += 1);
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
  }, [isAlive, loadDir]);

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

  const filter = { dirtyOnly, showHidden };

  const renderNodes = (rel: string, depth: number, ancestors: Set<string>): ReactNode => {
    if (ancestors.has(rel)) return null;
    const rawEntries = tree[rel];
    if (!rawEntries) return null;
    const entries = filterVisibleEntries(rawEntries, filter);
    if (entries.length === 0 && depth === 0) {
      return <div className={styles.empty}>{dirtyOnly ? "暂无未提交改动" : "目录为空"}</div>;
    }
    const nextAncestors = new Set(ancestors);
    nextAncestors.add(rel);
    const d = Math.min(depth, 8);
    const guides =
      d > 0
        ? Array.from({ length: d }, (_, idx) => (
            <span key={idx} className={styles.guide} aria-hidden="true" />
          ))
        : null;
    return entries.map((entry) => {
      if (entry.is_dir) {
        if (nextAncestors.has(entry.path)) return null;
        const compact = resolveCompactFolderChain(entry, tree, expanded, filter, nextAncestors);
        const open = Boolean(expanded[entry.path]);
        const busy = compact.chain.some((item) => Boolean(loadingDir[item.path]));
        const statusTitle = gitStatusTitle(compact.tail);
        const chainAncestors = new Set(nextAncestors);
        for (let i = 0; i < compact.chain.length - 1; i += 1) {
          chainAncestors.add(compact.chain[i]!.path);
        }
        return (
          <div key={entry.path}>
            <button
              type="button"
              className={styles.row}
              data-git={compact.gitStatus || undefined}
              data-ignored={compact.gitIgnored ? "true" : undefined}
              title={statusTitle ? `${compact.tail.path} · ${statusTitle}` : compact.tail.path}
              onClick={() => toggleDirChain(compact.chain, nextAncestors)}
            >
              {guides}
              <span className={styles.caret}>
                <Icon name={open ? "chevD" : "chevR"} size={12} />
              </span>
              <span className={styles.fileIco}>
                {open ? (
                  <DefaultFolderOpenedIcon width={16} height={16} />
                ) : (
                  <FolderIcon folderName={compact.tail.name} width={16} height={16} />
                )}
              </span>
              <span className={styles.name}>{compact.label}</span>
              {busy ? (
                <span className={styles.size}>…</span>
              ) : compact.gitStatus ? (
                <span
                  className={styles.gitDot}
                  data-git={compact.gitStatus}
                  aria-label={statusTitle}
                />
              ) : null}
            </button>
            {open && !chainAncestors.has(compact.tail.path)
              ? renderNodes(compact.tail.path, depth + 1, chainAncestors)
              : null}
          </div>
        );
      }

      const statusTitle = gitStatusTitle(entry);
      return (
        <div key={entry.path} className={styles.rowWrap}>
          <button
            type="button"
            className={styles.row}
            data-git={entry.git_status || undefined}
            data-ignored={entry.git_ignored ? "true" : undefined}
            title={statusTitle ? `${entry.path} · ${statusTitle}` : entry.path}
            onClick={() => void openFile(entry.path, { entry })}
          >
            {guides}
            <span className={styles.caret} />
            <span className={styles.fileIco}>
              <FileIcon fileName={entry.name} autoAssign width={16} height={16} />
            </span>
            <span className={styles.name}>{entry.name}</span>
            <span className={styles.size}>{formatBytes(entry.size)}</span>
            {entry.git_status ? (
              <span
                className={styles.gitBadge}
                data-git={entry.git_status}
                aria-label={statusTitle}
              >
                {entry.git_status}
              </span>
            ) : null}
          </button>
          <button
            type="button"
            className={styles.refBtn}
            title="插入路径到输入框"
            aria-label={`插入路径 ${entry.path}`}
            onClick={() => handleInsertRef(entry.path)}
          >
            <Icon name="inter" size={11} />
          </button>
        </div>
      );
    });
  };

  if (preview) {
    return (
      <FilePreviewPane
        key={`${preview.file.path}:${preview.line ?? 0}:${preview.endLine ?? 0}`}
        sessionId={session.id}
        file={preview.file}
        highlightLine={preview.line}
        highlightEndLine={preview.endLine}
        gitStatus={preview.gitStatus}
        gitPath={preview.gitPath}
        gitStaged={preview.gitStaged}
        canStepBack={history.length > 0}
        onBack={handlePreviewBack}
        onRefresh={() =>
          void openFile(preview.file.path, {
            line: preview.line,
            endLine: preview.endLine,
            keepHistory: true,
          })
        }
      />
    );
  }

  return (
    <div className={styles.root}>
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
        <EditorOpenMenu sessionId={session.id} />
        <IconButton title="刷新目录" onClick={refreshOpenDirs}>
          <Icon name="refresh" size={14} />
        </IconButton>
      </div>

      <div className={styles.list}>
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
                  onClick={() => void openFile(m.path, { line: m.line ?? undefined, entry: known })}
                >
                  <span className={styles.matchPath}>
                    <span className={styles.fileIco}>
                      <FileIcon
                        fileName={m.path.split("/").pop() ?? m.path}
                        autoAssign
                        width={14}
                        height={14}
                      />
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
          renderNodes("", 0, new Set())
        )}
      </div>
    </div>
  );
}
