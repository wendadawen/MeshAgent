// Git 分支总改动状态 Hook：自动探测切出分支并加载切出点至工作区的全量净改动清单与按需单文件/全量 Diff。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { errorLine } from "../../state/errors";
import { useMesh } from "../../state/store";
import type { GitBranchDiff, GitBranchInfo, GitFileChange } from "../../state/types";
import { loadGitBranchDiff } from "../../state/workspace";
import { useHubSlotGuard } from "../hooks";
import { buildCompareBaseGroups } from "./gitGraph";

const MAX_BRANCH_DIFF_CACHE = 24;
const FULL_DIFF_CACHE_KEY = "\0__ALL__";

export interface BranchDiffView {
  baseRef: string;
  title: string;
  path: string | null;
  diff: string;
  truncated: boolean;
}

export function useGitBranchDiff(opts: {
  sessionId: string;
  active: boolean;
  graphTick: number;
  currentBranch: string | null;
  branches: readonly GitBranchInfo[];
  onClearOtherDiffs: () => void;
}) {
  const { sessionId, active, graphTick, currentBranch, branches, onClearOtherDiffs } = opts;
  const connected = useMesh((s) => s.connection.state === "connected");
  const [open, setOpen] = useState(false);
  const [manualBase, setManualBase] = useState<string | null>(null);
  const [summary, setSummary] = useState<GitBranchDiff | null>(null);
  const [loadingSummary, setLoadingSummary] = useState(false);
  const [summaryErr, setSummaryErr] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const [activeDiff, setActiveDiff] = useState<BranchDiffView | null>(null);
  const [loadingDiff, setLoadingDiff] = useState(false);
  const [diffErr, setDiffErr] = useState<string | null>(null);

  const guard = useHubSlotGuard<"summary" | "diff">();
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
        const res = await loadGitBranchDiff(sessionId, {
          baseRef: baseOverride,
          includeDiff: false,
        });
        if (!alive()) return;
        setSummary(res);
        setSummaryErr(null);
      } catch (err) {
        if (!alive()) return;
        setSummaryErr(errorLine(err));
      } finally {
        if (alive()) setLoadingSummary(false);
      }
    },
    [sessionId, guard],
  );

  // 切换会话或图谱重新加载时重置单文件缓存并静默刷新分支总改动摘要。
  useEffect(() => {
    cacheRef.current.clear();
    if (!connected || !hasOtherBranch) {
      guard.invalidate("summary");
      setSummary(null);
      setSummaryErr(null);
      setLoadingSummary(false);
      return;
    }
    void fetchSummary(manualBase);
  }, [sessionId, connected, hasOtherBranch, graphTick, manualBase, fetchSummary, guard]);

  // 当前分支变更后清空过期的手动基线选择。
  const prevBranchRef = useRef(currentBranch);
  useEffect(() => {
    if (prevBranchRef.current !== currentBranch) {
      prevBranchRef.current = currentBranch;
      setManualBase(null);
      setActiveDiff(null);
      setDiffErr(null);
      setFilter("");
    }
  }, [currentBranch]);

  const selectBase = useCallback(
    (nextBase: string) => {
      const clean = nextBase.trim();
      if (!clean || clean === effectiveBase) return;
      cacheRef.current.clear();
      guard.invalidate("diff");
      setManualBase(clean);
      setActiveDiff(null);
      setDiffErr(null);
      setFilter("");
      setOpen(true);
    },
    [effectiveBase, guard],
  );

  const visibleFiles = useMemo<readonly GitFileChange[]>(() => {
    const files = summary?.files ?? [];
    const q = filter.trim().toLowerCase();
    if (!q) return files;
    return files.filter((f) => f.path.toLowerCase().includes(q));
  }, [summary?.files, filter]);

  const totals = useMemo(() => {
    let additions = 0;
    let deletions = 0;
    for (const f of summary?.files ?? []) {
      additions += f.additions;
      deletions += f.deletions;
    }
    return { additions, deletions };
  }, [summary?.files]);

  const closeDiff = useCallback(() => {
    guard.invalidate("diff");
    setActiveDiff(null);
    setDiffErr(null);
    setLoadingDiff(false);
  }, [guard]);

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
        const res = await loadGitBranchDiff(sessionId, {
          baseRef: base,
          path: filePath ?? undefined,
          includeDiff: filePath === null,
        });
        if (!alive()) return;
        const cache = cacheRef.current;
        cache.delete(cacheKey);
        cache.set(cacheKey, { diff: res.diff, truncated: res.truncated });
        while (cache.size > MAX_BRANCH_DIFF_CACHE) {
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
        setDiffErr(errorLine(err));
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

  const toggleOpen = useCallback(() => setOpen((v) => !v), []);

  const visible = Boolean(
    hasOtherBranch && (summary?.base_ref || manualBase || loadingSummary || summaryErr),
  );

  return {
    visible,
    open,
    toggleOpen,
    baseRef: effectiveBase,
    baseGroups,
    selectBase,
    summary,
    visibleFiles,
    totals,
    loadingSummary,
    summaryErr,
    filter,
    setFilter,
    activeDiff,
    loadingDiff,
    diffErr,
    openDiff,
    closeDiff,
    retrySummary: () => void fetchSummary(manualBase),
  };
}
