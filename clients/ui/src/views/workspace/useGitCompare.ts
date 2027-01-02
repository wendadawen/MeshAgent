// Git 对比改动状态 Hook：自动探测切出分支并加载切出点至工作区的全量净改动清单与按需单文件/全量 Diff。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { paneErrorText } from "./fileReviewHelpers";
import { useMesh } from "../../state/store";
import type { GitBranchInfo, GitCommitInfo, GitCompare, GitFileChange } from "../../state/types";
import { loadGitCompare, loadGitGraph } from "../../state/workspace";
import { useHubSlotGuard } from "../hooks";
import { buildCompareBaseGroups, layoutGitGraph } from "./gitGraph";

const MAX_COMPARE_CACHE = 24;
const FULL_DIFF_CACHE_KEY = "\0__ALL__";

/** 当前分支和基线差多少个提交；没差别返回 null。 */
export function compareText(summary: GitCompare | null): string | null {
  if (!summary?.base_ref) return null;
  const { base_ref: base, commit_count: ahead, behind_count: behind = 0 } = summary;
  if (ahead > 0) {
    const less = behind > 0 ? ` · 少 ${behind} 个` : "";
    return `比 ${base} 多 ${ahead} 个提交${less}`;
  }
  return behind > 0 ? `比 ${base} 少 ${behind} 个提交` : null;
}

export interface CompareDiffView {
  baseRef: string;
  title: string;
  path: string | null;
  diff: string;
  truncated: boolean;
}

const COMMIT_PAGE = 80;
const MAX_COMMITS = 200;

/** 「对比」页多出来的提交：展开分组时才读，摘要刷新或换基线后跟着重读。 */
function useCompareCommits(sessionId: string, summary: GitCompare | null) {
  const [open, setOpen] = useState(false);
  const [limit, setLimit] = useState(COMMIT_PAGE);
  const [retryTick, setRetryTick] = useState(0);
  const [loaded, setLoaded] = useState<{ base: string; commits: GitCommitInfo[] } | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const base = summary?.base_ref ?? null;
  const total = summary?.commit_count ?? 0;

  useEffect(() => {
    if (!open || !base || total === 0) return;
    let alive = true;
    setLoading(true);
    setError(null);
    loadGitGraph(sessionId, limit, null, null, base)
      .then((res) => {
        if (alive) setLoaded({ base, commits: res.commits });
      })
      .catch((err: unknown) => {
        if (alive) setError(paneErrorText(err));
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [sessionId, open, summary, base, total, limit, retryTick]);

  const commits = loaded && loaded.base === base ? loaded.commits : null;
  const rows = useMemo(() => layoutGitGraph(commits ?? []), [commits]);
  return {
    open,
    toggle: () => setOpen((v) => !v),
    total,
    rows,
    loading,
    error,
    retry: () => setRetryTick((n) => n + 1),
    hasMore: rows.length >= limit && limit < MAX_COMMITS && rows.length < total,
    loadMore: () => setLimit((n) => Math.min(MAX_COMMITS, n + 60)),
  };
}

export function useGitCompare(opts: {
  sessionId: string;
  active: boolean;
  graphTick: number;
  currentBranch: string | null;
  branches: readonly GitBranchInfo[];
  onClearOtherDiffs: () => void;
}) {
  const { sessionId, active, graphTick, currentBranch, branches, onClearOtherDiffs } = opts;
  const connected = useMesh((s) => s.connection.state === "connected");
  const [manualBase, setManualBase] = useState<string | null>(null);
  const [summary, setSummary] = useState<GitCompare | null>(null);
  const [loadingSummary, setLoadingSummary] = useState(false);
  const [summaryErr, setSummaryErr] = useState<string | null>(null);
  const [activeDiff, setActiveDiff] = useState<CompareDiffView | null>(null);
  const [loadingDiff, setLoadingDiff] = useState(false);
  const [diffErr, setDiffErr] = useState<string | null>(null);

  const guard = useHubSlotGuard<"summary" | "diff">();
  const commits = useCompareCommits(sessionId, summary);
  const cacheRef = useRef<Map<string, { diff: string; truncated: boolean }>>(new Map());
  const onClearOtherRef = useRef(onClearOtherDiffs);
  onClearOtherRef.current = onClearOtherDiffs;

  const baseGroups = useMemo(
    () => buildCompareBaseGroups(branches, currentBranch),
    [branches, currentBranch],
  );
  const hasOtherBranch = baseGroups.length > 0;

  const effectiveBase = manualBase ?? summary?.base_ref ?? null;

  const fetchSummary = useCallback(
    async (baseOverride: string | null) => {
      if (useMesh.getState().connection.state !== "connected") return;
      const alive = guard.begin("summary");
      setLoadingSummary(true);
      setSummaryErr(null);
      try {
        const res = await loadGitCompare(sessionId, {
          baseRef: baseOverride,
          includeDiff: false,
        });
        if (!alive()) return;
        setSummary(res);
        setSummaryErr(null);
      } catch (err) {
        if (!alive()) return;
        setSummaryErr(paneErrorText(err));
      } finally {
        if (alive()) setLoadingSummary(false);
      }
    },
    [sessionId, guard],
  );

  const closeDiff = useCallback(() => {
    guard.invalidate("diff");
    setActiveDiff(null);
    setDiffErr(null);
    setLoadingDiff(false);
  }, [guard]);

  // 切换会话、断连或图谱刷新时同步关闭对比 Diff、作废在途请求并重拉对比改动摘要。
  useEffect(() => {
    cacheRef.current.clear();
    closeDiff();
    if (!connected || !hasOtherBranch) {
      guard.invalidate("summary");
      setSummary(null);
      setSummaryErr(null);
      setLoadingSummary(false);
      return;
    }
    void fetchSummary(manualBase);
  }, [
    sessionId,
    currentBranch,
    connected,
    hasOtherBranch,
    graphTick,
    manualBase,
    fetchSummary,
    guard,
    closeDiff,
  ]);

  // 当前分支变更后清空过期的手动基线选择。
  const prevBranchRef = useRef(currentBranch);
  useEffect(() => {
    if (prevBranchRef.current !== currentBranch) {
      prevBranchRef.current = currentBranch;
      setManualBase(null);
      closeDiff();
    }
  }, [currentBranch, closeDiff]);

  const selectBase = useCallback(
    (nextBase: string) => {
      const clean = nextBase.trim();
      if (!clean || clean === effectiveBase) return;
      cacheRef.current.clear();
      closeDiff();
      setManualBase(clean);
    },
    [effectiveBase, closeDiff],
  );

  const files = useMemo<readonly GitFileChange[]>(() => summary?.files ?? [], [summary?.files]);

  const totals = useMemo(() => {
    let additions = 0;
    let deletions = 0;
    for (const f of summary?.files ?? []) {
      additions += f.additions;
      deletions += f.deletions;
    }
    return { additions, deletions };
  }, [summary?.files]);

  const openDiff = useCallback(
    async (filePath: string | null) => {
      const base = manualBase ?? summary?.base_ref ?? null;
      if (!base) return;
      onClearOtherRef.current();
      const cacheKey = `${base}\0${filePath ?? FULL_DIFF_CACHE_KEY}`;
      const title = filePath ?? `对比 ${base}`;
      const cached = cacheRef.current.get(cacheKey);
      if (cached) {
        guard.invalidate("diff");
        setLoadingDiff(false);
        setDiffErr(null);
        setActiveDiff({
          baseRef: base,
          title,
          path: filePath,
          diff: cached.diff,
          truncated: cached.truncated,
        });
        return;
      }
      const alive = guard.begin("diff");
      setLoadingDiff(true);
      setDiffErr(null);
      setActiveDiff({ baseRef: base, title, path: filePath, diff: "", truncated: false });
      try {
        const res = await loadGitCompare(sessionId, {
          baseRef: base,
          path: filePath ?? undefined,
          includeDiff: filePath === null,
        });
        if (!alive()) return;
        const cache = cacheRef.current;
        cache.delete(cacheKey);
        cache.set(cacheKey, { diff: res.diff, truncated: res.truncated });
        while (cache.size > MAX_COMPARE_CACHE) {
          const oldest = cache.keys().next().value;
          if (oldest === undefined) break;
          cache.delete(oldest);
        }
        setActiveDiff({
          baseRef: res.base_ref ?? base,
          title,
          path: filePath,
          diff: res.diff,
          truncated: res.truncated,
        });
      } catch (err) {
        if (!alive()) return;
        setDiffErr(paneErrorText(err));
      } finally {
        if (alive()) setLoadingDiff(false);
      }
    },
    [sessionId, manualBase, summary?.base_ref, guard],
  );

  useEffect(() => {
    if (!active || !activeDiff) return;
    return registerBackHandler(() => {
      closeDiff();
      return true;
    }, BACK_PRIORITY.view);
  }, [active, activeDiff, closeDiff]);

  const visible = Boolean(
    hasOtherBranch && (summary?.base_ref || manualBase || loadingSummary || summaryErr),
  );

  return {
    visible,
    baseRef: effectiveBase,
    baseGroups,
    selectBase,
    summary,
    commits,
    files,
    totals,
    loadingSummary,
    summaryErr,
    activeDiff,
    loadingDiff,
    diffErr,
    openDiff,
    closeDiff,
    retrySummary: () => void fetchSummary(manualBase),
  };
}
