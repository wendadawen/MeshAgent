// 工作区「文件」标签页：VS Code 风格目录树（Git 状态着色/冒泡、忽略置灰、单子目录合并、隐藏文件切换、缩进引导线与路径引用）。

import { DefaultFolderOpenedIcon, FileIcon, FolderIcon } from "@react-symbols/icons/utils";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { reportError } from "../../state/errors";
import { formatBytes } from "../../state/format";
import { toast, useMesh } from "../../state/store";
import type { FileContent, FileEntry, FileSearchMatch, Session } from "../../state/types";
import { clearFileOpenRequest, insertToComposer } from "../../state/ui";
import { listWorkspaceFiles, readWorkspaceFile, searchWorkspaceFiles } from "../../state/workspace";
import { EditorOpenMenu } from "./EditorOpenMenu";
import { FilePreviewPane } from "./filePreview";
import {
  filterVisibleEntries,
  formatFileMention,
  gitStatusTitle,
  resolveCompactFolderChain,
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
  const fileReqRef = useRef(0);
  const searchReqRef = useRef(0);
  const dirtyExpandSeqRef = useRef(0);
  const chainSeqRef = useRef(0);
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
    return () => {
      mountedRef.current = false;
      dirReqRef.current.clear();
      fileReqRef.current += 1;
      searchReqRef.current += 1;
      dirtyExpandSeqRef.current += 1;
      chainSeqRef.current += 1;
    };
  }, []);

  const loadDir = useCallback(
    async (rel: string): Promise<FileEntry[] | null> => {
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
        if (isAlive(epoch) && dirReqRef.current.get(rel) === seq) reportError(err);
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
    void loadDir("");
    for (const [dir, open] of Object.entries(expandedRef.current)) {
      if (open) void loadDir(dir);
    }
  }, [loadDir]);

  useEffect(() => {
    if (!connected) return;
    refreshOpenDirs();
  }, [refreshOpenDirs, connected]);

  // Agent 回合由忙碌转为结束时静默刷新已展开目录，实时同步新建/改动文件的 Git 状态。
  const isSessionBusy = session.status === "running" || session.status === "waiting_approval";
  const prevBusyRef = useRef(isSessionBusy);
  useEffect(() => {
    const wasBusy = prevBusyRef.current;
    prevBusyRef.current = isSessionBusy;
    if (wasBusy && !isSessionBusy && connected) {
      refreshOpenDirs();
    }
  }, [isSessionBusy, connected, refreshOpenDirs]);

  // 开启「仅看改动」时按有界深度自动展开含改动的文件夹，一次点击直达变更文件。
  const expandDirtyDirs = useCallback(async () => {
    const epoch = currentHubEpoch();
    const runSeq = (dirtyExpandSeqRef.current += 1);
    let fetched = 0;
    const queue: Array<{ dir: string; depth: number }> = [{ dir: "", depth: 0 }];
    const toExpand: string[] = [];

    while (queue.length > 0 && fetched < MAX_DIRTY_AUTO_FETCH) {
      if (!isAlive(epoch) || dirtyExpandSeqRef.current !== runSeq) return;
      const cur = queue.shift();
      if (!cur) break;
      let entries: FileEntry[] | undefined = treeRef.current[cur.dir];
      if (!entries) {
        fetched += 1;
        const loaded = await loadDir(cur.dir);
        if (!loaded || !isAlive(epoch) || dirtyExpandSeqRef.current !== runSeq) return;
        entries = loaded;
      }
      if (cur.depth >= MAX_DIRTY_AUTO_DEPTH) continue;
      for (const entry of entries) {
        if (entry.is_dir && entry.git_status) {
          toExpand.push(entry.path);
          queue.push({ dir: entry.path, depth: cur.depth + 1 });
        }
      }
    }

    if (toExpand.length > 0 && isAlive(epoch) && dirtyExpandSeqRef.current === runSeq) {
      setExpanded((prev) => {
        let changed = false;
        const next = { ...prev };
        for (const p of toExpand) {
          if (!next[p]) {
            next[p] = true;
            changed = true;
          }
        }
        return changed ? next : prev;
      });
    }
  }, [isAlive, loadDir]);

  useEffect(() => {
    const q = query.trim();
    if (!q) {
      searchReqRef.current += 1;
      setMatches(null);
      setSearching(false);
      return;
    }
    const epoch = currentHubEpoch();
    const seq = (searchReqRef.current += 1);
    const timer = window.setTimeout(() => {
      if (!isAlive(epoch) || searchReqRef.current !== seq) return;
      setSearching(true);
      void searchWorkspaceFiles(session.id, q)
        .then((res) => {
          if (isAlive(epoch) && searchReqRef.current === seq) setMatches(res);
        })
        .catch((err) => {
          if (isAlive(epoch) && searchReqRef.current === seq) reportError(err);
        })
        .finally(() => {
          if (isAlive(epoch) && searchReqRef.current === seq) setSearching(false);
        });
    }, 220);
    return () => {
      window.clearTimeout(timer);
      searchReqRef.current += 1;
    };
  }, [query, session.id, isAlive]);

  const entryByPath = useMemo(() => {
    const map = new Map<string, FileEntry>();
    for (const list of Object.values(tree)) {
      for (const item of list) map.set(item.path, item);
    }
    return map;
  }, [tree]);

  const entryByPathRef = useRef(entryByPath);
  entryByPathRef.current = entryByPath;

  const hasExpanded = useMemo(() => Object.values(expanded).some(Boolean), [expanded]);

  const expandSingleChain = useCallback(
    async (startPath: string, seq: number) => {
      const epoch = currentHubEpoch();
      let curPath = startPath;
      for (let hop = 0; hop < MAX_COMPACT_EXPAND_HOPS; hop += 1) {
        const entries = treeRef.current[curPath] ?? (await loadDir(curPath));
        if (!entries || !isAlive(epoch) || chainSeqRef.current !== seq) return;
        const visible = filterVisibleEntries(entries, filterRef.current);
        const only = visible.length === 1 ? visible[0] : undefined;
        if (!only || !only.is_dir || only.git_ignored) return;
        setExpanded((prev) => (prev[only.path] ? prev : { ...prev, [only.path]: true }));
        curPath = only.path;
      }
      if (!treeRef.current[curPath] && isAlive(epoch) && chainSeqRef.current === seq) {
        await loadDir(curPath);
      }
    },
    [isAlive, loadDir],
  );

  const toggleDirChain = (chain: FileEntry[]) => {
    const head = chain[0];
    if (!head) return;
    const seq = (chainSeqRef.current += 1);
    const isOpen = Boolean(expanded[head.path]);
    if (isOpen) {
      setExpanded((prev) => {
        const next = { ...prev };
        for (const item of chain) next[item.path] = false;
        return next;
      });
      return;
    }
    setExpanded((prev) => ({ ...prev, [head.path]: true }));
    void expandSingleChain(head.path, seq);
  };

  const handleInsertRef = (path: string) => {
    insertToComposer(session.id, formatFileMention(path));
    toast("已插入路径到输入框", "check");
  };

  const previewRef = useRef<PreviewEntry | null>(null);
  previewRef.current = preview;
  const historyRef = useRef<PreviewEntry[]>([]);
  historyRef.current = history;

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
      const seq = (fileReqRef.current += 1);
      setLoadingFile(true);
      try {
        const file = await readWorkspaceFile(session.id, rel);
        if (isAlive(epoch) && fileReqRef.current === seq) {
          const prev = previewRef.current;
          if (opts?.pushHistory && prev && prev.file.path !== file.path) {
            setHistory((stack) => [...stack.slice(-19), prev]);
          } else if (!opts?.pushHistory && !opts?.keepHistory) {
            setHistory([]);
          }
          const meta = opts?.entry ?? entryByPathRef.current.get(file.path);
          const samePrev = opts?.keepHistory && prev?.file.path === file.path ? prev : null;
          setPreview({
            file,
            line: opts?.line,
            endLine: opts?.endLine,
            gitStatus: meta?.git_status ?? samePrev?.gitStatus,
            gitPath: meta?.git_path ?? samePrev?.gitPath,
            gitStaged: meta?.git_staged ?? samePrev?.gitStaged,
          });
        }
      } catch (err) {
        if (isAlive(epoch) && fileReqRef.current === seq) reportError(err);
      } finally {
        if (isAlive(epoch) && fileReqRef.current === seq) setLoadingFile(false);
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
    fileReqRef.current += 1;
    setLoadingFile(false);
    const stack = historyRef.current;
    if (stack.length === 0) {
      setPreview(null);
      return;
    }
    const prev = stack[stack.length - 1] ?? null;
    setHistory(stack.slice(0, -1));
    setPreview(prev);
  };

  const filter = { dirtyOnly, showHidden };

  const renderNodes = (rel: string, depth: number) => {
    const rawEntries = tree[rel];
    if (!rawEntries) return null;
    const entries = filterVisibleEntries(rawEntries, filter);
    if (entries.length === 0 && depth === 0) {
      return <div className={styles.empty}>{dirtyOnly ? "暂无未提交改动" : "目录为空"}</div>;
    }
    const d = Math.min(depth, 8);
    return entries.map((entry) => {
      if (entry.is_dir) {
        const compact = resolveCompactFolderChain(entry, tree, expanded, filter);
        const open = Boolean(expanded[entry.path]);
        const busy = compact.chain.some((item) => Boolean(loadingDir[item.path]));
        const statusTitle = gitStatusTitle(compact.tail);
        return (
          <div key={entry.path}>
            <button
              type="button"
              className={styles.row}
              data-git={compact.gitStatus || undefined}
              data-ignored={compact.gitIgnored ? "true" : undefined}
              title={statusTitle ? `${compact.tail.path} · ${statusTitle}` : compact.tail.path}
              onClick={() => toggleDirChain(compact.chain)}
            >
              {d > 0
                ? Array.from({ length: d }, (_, idx) => (
                    <span key={idx} className={styles.guide} aria-hidden="true" />
                  ))
                : null}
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
            {open ? renderNodes(compact.tail.path, depth + 1) : null}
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
            {d > 0
              ? Array.from({ length: d }, (_, idx) => (
                  <span key={idx} className={styles.guide} aria-hidden="true" />
                ))
              : null}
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
              else dirtyExpandSeqRef.current += 1;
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
              dirtyExpandSeqRef.current += 1;
              chainSeqRef.current += 1;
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
              const known = entryByPath.get(m.path);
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
          renderNodes("", 0)
        )}
      </div>
    </div>
  );
}
