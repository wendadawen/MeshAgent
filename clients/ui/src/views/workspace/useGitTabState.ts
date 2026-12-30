// Git 标签页数据与竞态槽位 Hook：四槽位严格隔离（graph/commit/dirty/fileDiff），消除加载卡死与刷新残留。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { errorLine, reportError } from "../../state/errors";
import { useMesh } from "../../state/store";
import type {
  GitCommitDetail,
  GitStatusFile,
  Session,
  WorkspaceReturnTarget,
} from "../../state/types";
import { clearGitCommitRequest, restoreWorkspaceReturnTarget } from "../../state/ui";
import {
  loadGitCommit,
  loadGitDiff,
  loadGitGraph,
  type GitGraphResult,
} from "../../state/workspace";
import { useHubSlotGuard, useNarrow } from "../hooks";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { buildBranchGroups, CURRENT_BRANCH_VALUE, layoutGitGraph } from "./gitGraph";

export const fileDiffKey = (sha: string, path: string) => `${sha}\0${path}`;

const MAX_GIT_CACHE_ENTRIES = 24;

function touchLruMap<T>(prev: ReadonlyMap<string, T>, key: string): Map<string, T> | null {
  if (!prev.has(key)) return null;
  let lastKey: string | undefined;
  for (const k of prev.keys()) lastKey = k;
  if (lastKey === key) return null;
  const next = new Map(prev);
  const val = next.get(key)!;
  next.delete(key);
  next.set(key, val);
  return next;
}

function putLruMap<T>(
  prev: ReadonlyMap<string, T>,
  entries: ReadonlyArray<readonly [string, T]>,
): Map<string, T> {
  const next = new Map(prev);
  for (const [key, value] of entries) {
    next.delete(key);
    next.set(key, value);
  }
  while (next.size > MAX_GIT_CACHE_ENTRIES) {
    const oldest = next.keys().next().value;
    if (oldest === undefined) break;
    next.delete(oldest);
  }
  return next;
}

export function useGitTabState(session: Session, active: boolean) {
  const connected = useMesh((s) => s.connection.state === "connected");
  const [graph, setGraph] = useState<GitGraphResult | null>(null);
  const [graphTick, setGraphTick] = useState(0);
  const [loading, setLoading] = useState(false);
  const [selectedBranch, setSelectedBranch] = useState(CURRENT_BRANCH_VALUE);
  const [searchText, setSearchText] = useState("");
  const [limit, setLimit] = useState(80);
  const [dirtyCollapsed, setDirtyCollapsed] = useState(false);
  const [dirtyFilter, setDirtyFilter] = useState("");
  const [dirtyDiff, setDirtyDiff] = useState<{
    title: string;
    path: string | null;
    staged: boolean;
    diff: string;
    truncated: boolean;
  } | null>(null);

  const [expandedSha, setExpandedSha] = useState<string | null>(null);
  const [commitDetails, setCommitDetails] = useState<ReadonlyMap<string, GitCommitDetail>>(
    () => new Map(),
  );
  const [loadingCommitSha, setLoadingCommitSha] = useState<string | null>(null);
  const [detailFileFilter, setDetailFileFilter] = useState("");
  const [activeFileDiff, setActiveFileDiff] = useState<{ sha: string; path: string } | null>(null);
  const [fileDiffCache, setFileDiffCache] = useState<
    ReadonlyMap<string, { diff: string | null; truncated: boolean }>
  >(() => new Map());
  const [loadingFileDiff, setLoadingFileDiff] = useState(false);
  const [fileDiffErr, setFileDiffErr] = useState<string | null>(null);
  const [loadingDirty, setLoadingDirty] = useState(false);
  const narrow = useNarrow();
  const commitReturnToRef = useRef<WorkspaceReturnTarget | null>(null);

  const guard = useHubSlotGuard<"graph" | "commit" | "dirty" | "fileDiff">();
  const gitCommitRequest = useMesh((s) => s.gitCommitRequest);
  const prevConnectedRef = useRef(connected);
  const prevSessionIdRef = useRef(session.id);
  const graphRef = useRef(graph);
  graphRef.current = graph;
  const commitDetailsRef = useRef(commitDetails);
  commitDetailsRef.current = commitDetails;
  const fileDiffCacheRef = useRef(fileDiffCache);
  fileDiffCacheRef.current = fileDiffCache;
  const activeFileDiffRef = useRef(activeFileDiff);
  activeFileDiffRef.current = activeFileDiff;
  const pendingFocusRef = useRef<{ sha: string; file: string } | null>(null);
  const searchTimerRef = useRef<number | null>(null);
  const prevLimitRef = useRef<{ from: number; to: number; query: string; branch: string } | null>(
    null,
  );

  const clearSearchTimer = useCallback(() => {
    if (searchTimerRef.current !== null) {
      window.clearTimeout(searchTimerRef.current);
      searchTimerRef.current = null;
    }
  }, []);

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
        if (!alive()) return;
        prevLimitRef.current = null;
        // 若用户显式选中的命名分支已被外部删除，自动回退至当前默认分支避免持续携带无效参数。
        if (
          branchVal &&
          branchVal !== CURRENT_BRANCH_VALUE &&
          !data.branches.some((b) => b.name === branchVal)
        ) {
          setGraph(data);
          setSelectedBranch(CURRENT_BRANCH_VALUE);
          return;
        }
        setGraph(data);
        setGraphTick((n) => n + 1);
      } catch (err) {
        if (alive()) {
          // 仅在原翻页请求本身失败时回滚 limit，防止搜索/切分支打断后的跨操作误回滚。
          const rollback = prevLimitRef.current;
          prevLimitRef.current = null;
          if (
            rollback &&
            rollback.to === limitVal &&
            rollback.query === queryVal &&
            rollback.branch === branchVal
          ) {
            setLimit(rollback.from);
          }
          reportError(err);
        }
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
        clearSearchTimer();
        guard.invalidate("graph");
        guard.invalidate("commit");
        guard.invalidate("dirty");
        guard.invalidate("fileDiff");
        setLoading(false);
        setLoadingCommitSha(null);
        setLoadingDirty(false);
        setLoadingFileDiff(false);
        const curDiff = activeFileDiffRef.current;
        if (curDiff && !fileDiffCacheRef.current.has(fileDiffKey(curDiff.sha, curDiff.path))) {
          setFileDiffErr("连接已断开，未能加载该文件 Diff，重连后可重试");
        }
      }
      return;
    }
    if (!searchText) {
      clearSearchTimer();
      void reload(selectedBranch, "", limit);
      return () => {
        guard.invalidate("graph");
        setLoading(false);
      };
    }
    clearSearchTimer();
    searchTimerRef.current = window.setTimeout(() => {
      searchTimerRef.current = null;
      void reload(selectedBranch, searchText, limit);
    }, 220);
    return () => {
      clearSearchTimer();
      guard.invalidate("graph");
      setLoading(false);
    };
  }, [reload, selectedBranch, searchText, limit, connected, session.cwd, guard, clearSearchTimer]);

  const loadMore = useCallback(() => {
    if (!connected || loading) return;
    setLimit((n) => {
      const next = Math.min(200, n + 60);
      if (next !== n) {
        prevLimitRef.current = { from: n, to: next, query: searchText, branch: selectedBranch };
      }
      return next;
    });
  }, [connected, loading, searchText, selectedBranch]);

  const closeDirtyDiff = useCallback(() => {
    guard.invalidate("dirty");
    setLoadingDirty(false);
    setDirtyDiff(null);
  }, [guard]);

  const dismissActiveFileDiff = useCallback(() => {
    guard.invalidate("fileDiff");
    pendingFocusRef.current = null;
    setLoadingFileDiff(false);
    setFileDiffErr(null);
    setActiveFileDiff(null);
  }, [guard]);

  const closeActiveFileDiff = useCallback(() => {
    dismissActiveFileDiff();
    const origin = commitReturnToRef.current;
    if (origin) {
      commitReturnToRef.current = null;
      restoreWorkspaceReturnTarget(session.id, origin, narrow);
    }
  }, [dismissActiveFileDiff, session.id, narrow]);

  const fetchSingleFileDiff = useCallback(
    (sha: string, filePath: string) => {
      const key = fileDiffKey(sha, filePath);
      guard.invalidate("dirty");
      setLoadingDirty(false);
      setDirtyDiff(null);
      setActiveFileDiff({ sha, path: filePath });
      setFileDiffErr(null);
      if (fileDiffCacheRef.current.has(key)) {
        setFileDiffCache((prev) => touchLruMap(prev, key) ?? prev);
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
            setFileDiffCache((prev) =>
              putLruMap(prev, [[key, { diff: res.diff, truncated: res.truncated }]]),
            );
          }
        } catch (err) {
          if (fileAlive()) {
            setFileDiffErr(errorLine(err) || "加载该文件 Diff 失败，可点击重试");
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
      if (toggle) commitReturnToRef.current = null;
      guard.invalidate("dirty");
      setLoadingDirty(false);
      if (toggle && !focusFile && expandedSha === sha) {
        guard.invalidate("commit");
        setLoadingCommitSha(null);
        setExpandedSha(null);
        setDetailFileFilter("");
        return;
      }
      setExpandedSha(sha);
      setDetailFileFilter("");
      pendingFocusRef.current = focusFile ? { sha, file: focusFile } : null;

      const cached = commitDetailsRef.current.get(sha);
      if (cached) {
        setCommitDetails((prev) => touchLruMap(prev, sha) ?? prev);
        // 短 SHA 命中后归一化为完整 SHA，避免图内提交重复渲染顶置 standalone 面板。
        if (cached.sha !== sha) {
          setExpandedSha(cached.sha);
          if (pendingFocusRef.current?.sha === sha) {
            pendingFocusRef.current = { sha: cached.sha, file: pendingFocusRef.current.file };
          }
        }
        // 命中缓存时也作废在途 commit 槽并清掉旧加载态，避免早先慢提交回包反写。
        guard.invalidate("commit");
        setLoadingCommitSha(null);
        if (focusFile) {
          const curGraph = graphRef.current;
          const matched = cached.files.find(
            (f) =>
              f.path === focusFile ||
              repoPathToWorkspacePath(f.path, curGraph?.repo_prefix) === focusFile,
          )?.path;
          if (matched) {
            pendingFocusRef.current = null;
            fetchSingleFileDiff(cached.sha, matched);
          } else if (curGraph) {
            pendingFocusRef.current = null;
          }
        }
        return;
      }

      const alive = guard.begin("commit");
      setLoadingCommitSha(sha);
      try {
        const detail = await loadGitCommit(session.id, sha);
        if (!alive()) return;
        if (detail.sha !== sha) {
          setExpandedSha((cur) => (cur === sha ? detail.sha : cur));
          if (pendingFocusRef.current?.sha === sha) {
            pendingFocusRef.current = { sha: detail.sha, file: pendingFocusRef.current.file };
          }
        }
        setCommitDetails((prev) =>
          putLruMap(
            prev,
            detail.sha === sha
              ? [[sha, detail]]
              : [
                  [sha, detail],
                  [detail.sha, detail],
                ],
          ),
        );
        if (focusFile) {
          const curGraph = graphRef.current;
          const matched = detail.files.find(
            (f) =>
              f.path === focusFile ||
              repoPathToWorkspacePath(f.path, curGraph?.repo_prefix) === focusFile,
          )?.path;
          if (matched) {
            pendingFocusRef.current = null;
            fetchSingleFileDiff(detail.sha, matched);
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
    const detail = commitDetails.get(pending.sha);
    if (!detail) return;
    pendingFocusRef.current = null;
    const matched = detail.files.find(
      (f) =>
        f.path === pending.file ||
        repoPathToWorkspacePath(f.path, graph.repo_prefix) === pending.file,
    )?.path;
    if (!matched) return;
    fetchSingleFileDiff(detail.sha, matched);
  }, [graph, commitDetails, fetchSingleFileDiff]);

  useEffect(() => {
    if (!gitCommitRequest || gitCommitRequest.sessionId !== session.id) return;
    clearGitCommitRequest(gitCommitRequest.tick);
    commitReturnToRef.current = null;
    closeDirtyDiff();
    dismissActiveFileDiff();
    if (gitCommitRequest.filePath && gitCommitRequest.returnTo) {
      commitReturnToRef.current = gitCommitRequest.returnTo;
    }
    void openCommit(gitCommitRequest.sha, gitCommitRequest.filePath, false);
  }, [gitCommitRequest, session.id, closeDirtyDiff, dismissActiveFileDiff, openCommit]);

  useEffect(() => {
    if (!active) commitReturnToRef.current = null;
  }, [active]);

  const openDirtyDiff = useCallback(
    async (file: GitStatusFile | null) => {
      commitReturnToRef.current = null;
      const alive = guard.begin("dirty");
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
    },
    [guard, session.id],
  );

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
  // 有未提交改动时首帧即展开（零二次渲染闪烁）；用户手动收起后在当前会话/分支内保持收起。
  const dirtyOpen = dirtyCount > 0 && !dirtyCollapsed;
  useEffect(() => {
    if (prevSessionIdRef.current !== session.id) {
      prevSessionIdRef.current = session.id;
      setDirtyCollapsed(false);
      setDirtyFilter("");
      setSelectedBranch(CURRENT_BRANCH_VALUE);
      setLimit(80);
      setGraph(null);
    }
  }, [session.id]);

  useEffect(() => {
    if (dirtyCount < 6 && dirtyFilter) setDirtyFilter("");
  }, [dirtyCount, dirtyFilter]);

  const toggleDirtyOpen = useCallback(() => {
    setDirtyCollapsed((v) => !v);
  }, []);

  const dirtyKeyword = dirtyCount >= 6 ? dirtyFilter.trim().toLowerCase() : "";
  const visibleDirtyFiles = useMemo(() => {
    const files = graph?.dirty_files ?? [];
    if (!dirtyKeyword) return files;
    return files.filter((f) => f.path.toLowerCase().includes(dirtyKeyword));
  }, [graph?.dirty_files, dirtyKeyword]);

  const currentBranchName = useMemo(
    () =>
      graph?.branches.find((b) => b.current && !b.remote)?.name ??
      (graph?.branch && graph.branch !== CURRENT_BRANCH_VALUE ? graph.branch : undefined),
    [graph],
  );
  const branchGroups = useMemo(
    () => buildBranchGroups(graph?.branches ?? [], currentBranchName),
    [graph?.branches, currentBranchName],
  );
  const activeBranchValue =
    selectedBranch === CURRENT_BRANCH_VALUE &&
    currentBranchName &&
    graph?.branches.some((b) => !b.remote && b.name === currentBranchName)
      ? currentBranchName
      : selectedBranch;
  const rows = useMemo(() => layoutGitGraph(graph?.commits ?? []), [graph?.commits]);

  const selectBranch = useCallback(
    (nextBranch: string) => {
      clearSearchTimer();
      guard.invalidate("commit");
      guard.invalidate("dirty");
      guard.invalidate("fileDiff");
      pendingFocusRef.current = null;
      prevLimitRef.current = null;
      setLoadingCommitSha(null);
      setLoadingDirty(false);
      setDirtyDiff(null);
      setLoadingFileDiff(false);
      setFileDiffErr(null);
      setExpandedSha(null);
      setActiveFileDiff(null);
      setDetailFileFilter("");
      commitDetailsRef.current = new Map();
      fileDiffCacheRef.current = new Map();
      setCommitDetails(new Map());
      setFileDiffCache(new Map());
      setDirtyCollapsed(false);
      setGraph((prev) => (prev ? { ...prev, commits: [], dirty_files: [] } : null));
      setSelectedBranch(nextBranch);
      setLimit(80);
    },
    [clearSearchTimer, guard],
  );

  const refreshGraph = useCallback(() => {
    clearSearchTimer();
    guard.invalidate("commit");
    guard.invalidate("dirty");
    guard.invalidate("fileDiff");
    pendingFocusRef.current = null;
    prevLimitRef.current = null;
    setLoadingCommitSha(null);
    setLoadingDirty(false);
    setDirtyDiff(null);
    setLoadingFileDiff(false);
    setFileDiffErr(null);
    setExpandedSha(null);
    setActiveFileDiff(null);
    setDetailFileFilter("");
    commitDetailsRef.current = new Map();
    fileDiffCacheRef.current = new Map();
    setCommitDetails(new Map());
    setFileDiffCache(new Map());
    void reload(selectedBranch, searchText, limit);
  }, [clearSearchTimer, guard, reload, selectedBranch, searchText, limit]);

  const clearSubDiffs = useCallback(() => {
    commitReturnToRef.current = null;
    closeDirtyDiff();
    dismissActiveFileDiff();
  }, [closeDirtyDiff, dismissActiveFileDiff]);

  return {
    connected,
    graph,
    graphTick,
    loading,
    selectedBranch,
    activeBranchValue,
    selectBranch,
    searchText,
    setSearchText,
    limit,
    setLimit,
    loadMore,
    dirtyOpen,
    toggleDirtyOpen,
    dirtyFilter,
    setDirtyFilter,
    dirtyDiff,
    loadingDirty,
    expandedSha,
    setExpandedSha,
    commitDetails,
    loadingCommitSha,
    detailFileFilter,
    setDetailFileFilter,
    activeFileDiff,
    fileDiffCache,
    loadingFileDiff,
    fileDiffErr,
    branchGroups,
    visibleDirtyFiles,
    rows,
    openCommit,
    openDirtyDiff,
    closeDirtyDiff,
    closeActiveFileDiff,
    clearSubDiffs,
    fetchSingleFileDiff,
    refreshGraph,
  };
}
