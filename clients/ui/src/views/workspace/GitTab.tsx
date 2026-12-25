// 工作区「Git」标签页（只读增强）：完整分支名展示、未提交改动、提交搜索、无缝拓扑图、仿 VSCode 点选提交先展文件列表再按需看单文件 Diff。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { SearchableSelect } from "../../components/SearchableSelect";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { reportError } from "../../state/errors";
import { relAgo } from "../../state/format";
import type { GitCommitDetail, GitStatusFile, Session } from "../../state/types";
import {
  loadGitCommit,
  loadGitDiff,
  loadGitGraph,
  type GitGraphResult,
} from "../../state/workspace";
import { clearGitCommitRequest } from "../../state/ui";
import { useMesh } from "../../state/store";
import { useHubSlotGuard, useNow } from "../hooks";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { FilterInput } from "./FilterInput";
import {
  CommitRail,
  GitCommitDetailPane,
  GitCommitFilesPanel,
  GitDirtyDiffPane,
  GitDirtyFilesBox,
} from "./GitCommitDetail";
import { buildBranchGroups, filterDiffByFile, layoutGitGraph } from "./gitGraph";
import styles from "./GitTab.module.css";
import chrome from "./workspaceChrome.module.css";

const EMPTY_REFS: readonly string[] = [];

const fileDiffKey = (sha: string, path: string) => `${sha}\0${path}`;

export function GitTab(props: { session: Session; active?: boolean }) {
  const { session, active = true } = props;
  const connected = useMesh((s) => s.connection.state === "connected");
  const now = useNow(active ? 60_000 : null);
  const [graph, setGraph] = useState<GitGraphResult | null>(null);
  const [loading, setLoading] = useState(false);
  const [selectedBranch, setSelectedBranch] = useState("");
  const [searchText, setSearchText] = useState("");
  const [limit, setLimit] = useState(80);
  const [dirtyOpen, setDirtyOpen] = useState(false);
  const [dirtyFilter, setDirtyFilter] = useState("");
  const [dirtyDiff, setDirtyDiff] = useState<{
    title: string;
    path: string | null;
    staged: boolean;
    diff: string;
    truncated: boolean;
  } | null>(null);

  const [expandedSha, setExpandedSha] = useState<string | null>(null);
  const [commitDetails, setCommitDetails] = useState<Record<string, GitCommitDetail>>({});
  const [loadingCommitSha, setLoadingCommitSha] = useState<string | null>(null);
  const [detailFileFilter, setDetailFileFilter] = useState("");
  const [activeFileDiff, setActiveFileDiff] = useState<{ sha: string; path: string } | null>(null);
  const [fileDiffCache, setFileDiffCache] = useState<
    Record<string, { diff: string | null; truncated: boolean }>
  >({});
  const [loadingFileDiff, setLoadingFileDiff] = useState(false);
  const [fileDiffErr, setFileDiffErr] = useState<string | null>(null);
  const [loadingDirty, setLoadingDirty] = useState(false);

  const guard = useHubSlotGuard<"graph" | "detail" | "fileDiff">();
  const gitCommitRequest = useMesh((s) => s.gitCommitRequest);
  const prevConnectedRef = useRef(connected);
  const graphRef = useRef(graph);
  graphRef.current = graph;
  const commitDetailsRef = useRef(commitDetails);
  commitDetailsRef.current = commitDetails;
  const fileDiffCacheRef = useRef(fileDiffCache);
  fileDiffCacheRef.current = fileDiffCache;
  const pendingFocusRef = useRef<{ sha: string; file: string } | null>(null);

  const reload = useCallback(
    async (branchVal: string, queryVal: string, limitVal: number) => {
      if (useMesh.getState().connection.state !== "connected") return;
      const alive = guard.begin("graph");
      setLoading(true);
      try {
        const data = await loadGitGraph(
          session.id,
          limitVal,
          branchVal || null,
          queryVal.trim() || null,
        );
        if (alive()) setGraph(data);
      } catch (err) {
        if (alive()) reportError(err);
      } finally {
        if (alive()) setLoading(false);
      }
    },
    [session.id, guard],
  );

  useEffect(() => {
    const justDisconnected = prevConnectedRef.current && !connected;
    prevConnectedRef.current = connected;
    if (!connected) {
      if (justDisconnected) {
        guard.invalidate("graph");
        setLoading(false);
      }
      return;
    }
    if (!searchText) {
      void reload(selectedBranch, "", limit);
      return () => {
        guard.invalidate("graph");
      };
    }
    const timer = window.setTimeout(() => {
      void reload(selectedBranch, searchText, limit);
    }, 220);
    return () => {
      window.clearTimeout(timer);
      guard.invalidate("graph");
    };
  }, [reload, selectedBranch, searchText, limit, connected, session.cwd, guard]);

  const closeDirtyDiff = useCallback(() => {
    guard.invalidate("detail");
    setLoadingDirty(false);
    setDirtyDiff(null);
  }, [guard]);

  const closeActiveFileDiff = useCallback(() => {
    guard.invalidate("fileDiff");
    pendingFocusRef.current = null;
    setLoadingFileDiff(false);
    setFileDiffErr(null);
    setActiveFileDiff(null);
  }, [guard]);

  const fetchSingleFileDiff = useCallback(
    (sha: string, filePath: string, preloaded?: GitCommitDetail | null) => {
      const key = fileDiffKey(sha, filePath);
      setActiveFileDiff({ sha, path: filePath });
      setFileDiffErr(null);
      if (fileDiffCacheRef.current[key]) {
        guard.invalidate("fileDiff");
        setLoadingFileDiff(false);
        return;
      }
      // 兼容单测或非截断预加载的整包 diff：若已自带完整 diff 且未截断则直接本地切分，否则按单文件按需拉取。
      if (preloaded && preloaded.diff && !preloaded.truncated) {
        const extracted = filterDiffByFile(preloaded.diff, filePath);
        setFileDiffCache((prev) => ({
          ...prev,
          [key]: { diff: extracted, truncated: false },
        }));
        guard.invalidate("fileDiff");
        setLoadingFileDiff(false);
        return;
      }
      const fileAlive = guard.begin("fileDiff");
      setLoadingFileDiff(true);
      void (async () => {
        try {
          const res = await loadGitCommit(session.id, sha, filePath);
          if (fileAlive()) {
            setFileDiffCache((prev) => ({
              ...prev,
              [key]: { diff: res.diff, truncated: res.truncated },
            }));
          }
        } catch (err) {
          if (fileAlive()) {
            reportError(err);
            setFileDiffErr("加载该文件 Diff 失败，可点击重试");
          }
        } finally {
          if (fileAlive()) setLoadingFileDiff(false);
        }
      })();
    },
    [guard, session.id],
  );

  const openCommit = useCallback(
    async (sha: string, focusFile?: string, toggle = false) => {
      if (toggle && !focusFile && expandedSha === sha) {
        guard.invalidate("detail");
        setLoadingCommitSha(null);
        setExpandedSha(null);
        setDetailFileFilter("");
        return;
      }
      setExpandedSha(sha);
      setDetailFileFilter("");
      pendingFocusRef.current = focusFile ? { sha, file: focusFile } : null;

      const cached = commitDetailsRef.current[sha];
      if (cached) {
        if (focusFile) {
          const curGraph = graphRef.current;
          const matched = cached.files.find(
            (f) =>
              f.path === focusFile ||
              repoPathToWorkspacePath(f.path, curGraph?.repo_prefix) === focusFile,
          )?.path;
          if (matched) {
            pendingFocusRef.current = null;
            fetchSingleFileDiff(cached.sha, matched, cached);
          } else if (curGraph) {
            pendingFocusRef.current = null;
          }
        }
        return;
      }

      const alive = guard.begin("detail");
      setLoadingCommitSha(sha);
      try {
        const detail = await loadGitCommit(session.id, sha);
        if (!alive()) return;
        setCommitDetails((prev) => ({ ...prev, [sha]: detail, [detail.sha]: detail }));
        if (focusFile) {
          const curGraph = graphRef.current;
          const matched = detail.files.find(
            (f) =>
              f.path === focusFile ||
              repoPathToWorkspacePath(f.path, curGraph?.repo_prefix) === focusFile,
          )?.path;
          if (matched) {
            pendingFocusRef.current = null;
            fetchSingleFileDiff(detail.sha, matched, detail);
          } else if (curGraph) {
            pendingFocusRef.current = null;
          }
        }
      } catch (err) {
        if (alive()) {
          pendingFocusRef.current = null;
          setExpandedSha((cur) => (cur === sha ? null : cur));
          reportError(err);
        }
      } finally {
        if (alive()) setLoadingCommitSha((cur) => (cur === sha ? null : cur));
      }
    },
    [expandedSha, fetchSingleFileDiff, guard, session.id],
  );

  useEffect(() => {
    const pending = pendingFocusRef.current;
    if (!pending || !graph) return;
    const detail = commitDetails[pending.sha];
    if (!detail) return;
    pendingFocusRef.current = null;
    const matched = detail.files.find(
      (f) =>
        f.path === pending.file ||
        repoPathToWorkspacePath(f.path, graph.repo_prefix) === pending.file,
    )?.path;
    if (!matched) return;
    fetchSingleFileDiff(detail.sha, matched, detail);
  }, [graph, commitDetails, fetchSingleFileDiff]);

  useEffect(() => {
    if (!gitCommitRequest || gitCommitRequest.sessionId !== session.id) return;
    clearGitCommitRequest(gitCommitRequest.tick);
    setDirtyDiff(null);
    setActiveFileDiff(null);
    void openCommit(gitCommitRequest.sha, gitCommitRequest.filePath, false);
  }, [gitCommitRequest, session.id, openCommit]);

  const openDirtyDiff = async (file: GitStatusFile | null) => {
    const alive = guard.begin("detail");
    setLoadingDirty(true);
    try {
      const res = await loadGitDiff(session.id, file?.path ?? null, {
        scope: file ? (file.staged ? "staged" : "unstaged") : "head",
        pathInRepo: true,
      });
      if (alive()) {
        setDirtyDiff({
          title: file ? file.path : "全部未提交改动",
          path: file?.path ?? null,
          staged: Boolean(file?.staged),
          diff: res.diff,
          truncated: res.truncated,
        });
      }
    } catch (err) {
      if (alive()) reportError(err);
    } finally {
      if (alive()) setLoadingDirty(false);
    }
  };

  const branchGroups = useMemo(() => buildBranchGroups(graph?.branches ?? []), [graph?.branches]);

  useEffect(() => {
    if (!active || (!dirtyDiff && !activeFileDiff)) return;
    return registerBackHandler(() => {
      if (dirtyDiff) {
        closeDirtyDiff();
        return true;
      }
      if (activeFileDiff) {
        closeActiveFileDiff();
        return true;
      }
      return false;
    }, BACK_PRIORITY.view);
  }, [active, dirtyDiff, activeFileDiff, closeDirtyDiff, closeActiveFileDiff]);

  const dirtyCount = graph?.dirty_files.length ?? 0;
  useEffect(() => {
    if (dirtyCount < 6 && dirtyFilter) setDirtyFilter("");
  }, [dirtyCount, dirtyFilter]);

  const dirtyKeyword = dirtyCount >= 6 ? dirtyFilter.trim().toLowerCase() : "";
  const visibleDirtyFiles = useMemo(() => {
    const files = graph?.dirty_files ?? [];
    if (!dirtyKeyword) return files;
    return files.filter((f) => f.path.toLowerCase().includes(dirtyKeyword));
  }, [graph?.dirty_files, dirtyKeyword]);

  const rows = useMemo(() => layoutGitGraph(graph?.commits ?? []), [graph?.commits]);
  const expandedInGraph = useMemo(
    () => Boolean(expandedSha && rows.some((r) => r.commit.sha === expandedSha)),
    [expandedSha, rows],
  );
  const standaloneDetail =
    expandedSha && !expandedInGraph ? (commitDetails[expandedSha] ?? null) : null;
  const activeDiffEntry = activeFileDiff
    ? fileDiffCache[fileDiffKey(activeFileDiff.sha, activeFileDiff.path)]
    : undefined;
  const showingSub = Boolean(dirtyDiff || activeFileDiff);

  return (
    <>
      {dirtyDiff ? (
        <GitDirtyDiffPane
          sessionId={session.id}
          title={dirtyDiff.title}
          path={dirtyDiff.path}
          staged={dirtyDiff.staged}
          repoPrefix={graph?.repo_prefix}
          diff={dirtyDiff.diff}
          truncated={dirtyDiff.truncated}
          onClose={closeDirtyDiff}
        />
      ) : activeFileDiff ? (
        <GitCommitDetailPane
          sessionId={session.id}
          sha={activeFileDiff.sha}
          filePath={activeFileDiff.path}
          repoPrefix={graph?.repo_prefix}
          diff={activeDiffEntry ? activeDiffEntry.diff : null}
          truncated={Boolean(activeDiffEntry?.truncated)}
          loading={loadingFileDiff}
          error={fileDiffErr}
          onClose={closeActiveFileDiff}
          onRetry={() =>
            fetchSingleFileDiff(
              activeFileDiff.sha,
              activeFileDiff.path,
              commitDetails[activeFileDiff.sha],
            )
          }
        />
      ) : null}

      <div hidden={showingSub} className={`${chrome.root} ${styles.gitRoot}`}>
        <div className={`${chrome.paneHeader} ${styles.gitHeader}`}>
          <div className={styles.branchSelect}>
            <SearchableSelect
              value={selectedBranch}
              groups={branchGroups}
              icon="branch"
              sheetTitle="切换分支"
              wide
              wrapOptions
              searchPlaceholder="搜索分支…"
              emptyText="没有匹配的分支"
              onChange={(v) => {
                guard.invalidate("detail");
                setLoadingCommitSha(null);
                setExpandedSha(null);
                setSelectedBranch(v);
                setLimit(80);
              }}
            />
          </div>
          <FilterInput
            variant="box"
            className={styles.searchInput}
            value={searchText}
            placeholder="搜索提交或 SHA"
            clearLabel="清空"
            onChange={setSearchText}
          />
          {graph && graph.dirty_files.length > 0 ? (
            <button
              type="button"
              className={dirtyOpen ? `${styles.dirtyChip} ${styles.dirtyChipOn}` : styles.dirtyChip}
              onClick={() => setDirtyOpen((v) => !v)}
            >
              {graph.dirty_files.length} 项未提交
            </button>
          ) : null}
          <IconButton
            title="刷新"
            onClick={() => {
              setCommitDetails({});
              setFileDiffCache({});
              void reload(selectedBranch, searchText, limit);
            }}
          >
            <Icon name="refresh" size={14} />
          </IconButton>
        </div>

        <div className={`${chrome.paneList} ${styles.list}`}>
          {dirtyOpen && graph && graph.dirty_files.length > 0 ? (
            <GitDirtyFilesBox
              sessionId={session.id}
              files={visibleDirtyFiles}
              totalCount={graph.dirty_files.length}
              repoPrefix={graph.repo_prefix}
              filter={dirtyFilter}
              onFilterChange={setDirtyFilter}
              onOpenDiff={(file) => void openDirtyDiff(file)}
            />
          ) : null}

          {loadingDirty ? <div className={chrome.paneEmpty}>正在加载…</div> : null}

          {standaloneDetail ? (
            <GitCommitFilesPanel
              sessionId={session.id}
              detail={standaloneDetail}
              repoPrefix={graph?.repo_prefix}
              refs={EMPTY_REFS}
              now={now}
              selectedFile={
                activeFileDiff?.sha === standaloneDetail.sha ? activeFileDiff.path : null
              }
              filter={detailFileFilter}
              standalone
              onFilterChange={setDetailFileFilter}
              onSelectFile={(path) =>
                fetchSingleFileDiff(standaloneDetail.sha, path, standaloneDetail)
              }
              onClose={() => setExpandedSha(null)}
            />
          ) : expandedSha && !expandedInGraph && loadingCommitSha === expandedSha ? (
            <div className={chrome.paneEmpty}>正在加载提交文件…</div>
          ) : null}

          {loading && !graph ? (
            <div className={chrome.paneEmpty}>正在读取 Git…</div>
          ) : rows.length === 0 ? (
            standaloneDetail ? null : (
              <div className={chrome.paneEmpty}>暂无提交记录</div>
            )
          ) : (
            <div className={styles.commitCard}>
              {rows.map((row) => {
                const { commit } = row;
                const age = relAgo(commit.timestamp, now);
                const summary = [commit.short_sha, commit.author, age].join(" · ");
                const isExpanded = expandedSha === commit.sha;
                const expandedDetail = isExpanded ? commitDetails[commit.sha] : undefined;
                return (
                  <div key={commit.sha} className={styles.commitItem}>
                    <button
                      type="button"
                      className={
                        isExpanded
                          ? `${styles.commitRow} ${styles.commitRowOpen}`
                          : styles.commitRow
                      }
                      aria-expanded={isExpanded}
                      title={[commit.message, summary, ...commit.refs].join("\n")}
                      onClick={() => void openCommit(commit.sha, undefined, true)}
                    >
                      <CommitRail row={row} />
                      <div className={styles.commitContent}>
                        <div className={styles.commitMain}>
                          <span className={styles.commitText}>{commit.message}</span>
                          <span className={styles.commitMeta}>
                            {commit.author} · {age}
                          </span>
                          <Icon
                            name={isExpanded ? "chevD" : "chevR"}
                            size={12}
                            className={styles.commitChev}
                          />
                        </div>
                        {commit.refs.length > 0 ? (
                          <div className={styles.refRow}>
                            {commit.refs.map((ref) => (
                              <span key={ref} className={styles.refPill} title={ref}>
                                <Icon name="branch" size={11} />
                                <span>{ref}</span>
                              </span>
                            ))}
                          </div>
                        ) : null}
                      </div>
                    </button>

                    {isExpanded ? (
                      expandedDetail ? (
                        <GitCommitFilesPanel
                          sessionId={session.id}
                          detail={expandedDetail}
                          repoPrefix={graph?.repo_prefix}
                          refs={EMPTY_REFS}
                          now={now}
                          rowSubject={commit.message}
                          selectedFile={
                            activeFileDiff?.sha === expandedDetail.sha ? activeFileDiff.path : null
                          }
                          filter={detailFileFilter}
                          onFilterChange={setDetailFileFilter}
                          onSelectFile={(path) =>
                            fetchSingleFileDiff(expandedDetail.sha, path, expandedDetail)
                          }
                        />
                      ) : loadingCommitSha === commit.sha ? (
                        <div className={styles.expandedLoading}>正在读取变更文件…</div>
                      ) : null
                    ) : null}
                  </div>
                );
              })}
              {rows.length >= limit && limit < 200 ? (
                <div className={styles.moreBar}>
                  <Button size="xs" onClick={() => setLimit((n) => Math.min(200, n + 60))}>
                    加载更多
                  </Button>
                </div>
              ) : null}
            </div>
          )}
        </div>
      </div>
    </>
  );
}
