// 工作区「Git」标签页：窄屏单栏下钻，宽屏（≥760px）自动切为仿 VS Code「左紧凑提交图谱 + 右实时对照 Diff」双栏工作台。

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { useAutoLoadOnScroll, useMinWidth } from "../../components/asyncHooks";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { SearchableSelect } from "../../components/SearchableSelect";
import { tokens } from "../../lib/format";
import { SIZE, usePrefs } from "../../state/prefs";
import type { GitBranchInfo, Session } from "../../state/types";
import { useDismiss, useNow, useSplitPaneDrag } from "../hooks";
import { FilterInput } from "../../components/FilterInput";
import { GitCompareList, GitCommitFilesPanel } from "./GitCommitDetail";
import { GitCommitError, GitCommitList } from "./GitCommitList";
import { LoadingSpin, PaneError } from "./fileReviewHelpers";
import { GitBranchName, GitInfoLine, GitSyncState, LineStats } from "./GitInfoLine";
import {
  GitChangedFileTree,
  useGitFileList,
  type GitChangedFileItem,
  type GitFileList,
} from "./GitChangedFileTree";
import { GitCommitDetailPane, GitDirtyDiffPane } from "./GitDiffPanes";
import { CURRENT_BRANCH_VALUE } from "./gitGraph";
import { compareText, useGitCompare } from "./useGitCompare";
import { fileDiffKey, useGitTabState } from "./useGitTabState";
import detailStyles from "./GitCommitDetail.module.css";
import styles from "./GitTab.module.css";
import chrome from "./workspaceChrome.module.css";

const SPLIT_GIT_MIN_WIDTH = 760;
const DIFF_SAFE_MIN_WIDTH = 340;
const EMPTY_BRANCHES: readonly GitBranchInfo[] = [];

type GitSubView = "commits" | "dirty" | "compare";

function GitGroup(props: {
  label: string;
  count: number;
  open: boolean;
  onToggle: () => void;
  children: ReactNode;
}) {
  return (
    <>
      <button
        type="button"
        className={styles.group}
        aria-expanded={props.open}
        onClick={props.onToggle}
      >
        <Icon name={props.open ? "chevD" : "chevR"} size={11} />
        <span>{props.label}</span>
        <span className={styles.groupCount}>{props.count}</span>
      </button>
      {props.open ? props.children : null}
    </>
  );
}

/** Git 页唯一的「⋯」：当前切页用得到的低频操作都收在这里。 */
function GitMoreMenu(props: {
  active: boolean;
  lists: readonly GitFileList[];
  onOpenAll?: () => void;
  onSearch?: () => void;
  refreshDisabled: boolean;
  onRefresh: () => void;
}) {
  const [open, setOpen] = useState(false);
  const anchorRef = useRef<HTMLDivElement | null>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss(anchorRef, open, close);
  useEffect(() => {
    if (!props.active) setOpen(false);
  }, [props.active]);
  const pick = (run: () => void) => () => {
    close();
    run();
  };
  const { onOpenAll, onSearch } = props;
  const lists = props.lists.filter((l) => l.toggleAll);
  const allCollapsed = lists.every((l) => l.allCollapsed);
  const toggleAll = () => {
    for (const list of lists) if (list.allCollapsed === allCollapsed) list.toggleAll?.();
  };
  return (
    <div className={detailStyles.moreAnchor} ref={anchorRef}>
      <IconButton
        title="Git 操作"
        aria-label="Git 操作"
        aria-haspopup="menu"
        aria-expanded={open}
        active={open}
        onClick={() => setOpen((v) => !v)}
      >
        <Icon name="more" size={14} />
      </IconButton>
      {open ? (
        <Popover placement="below-end" mobileSheet sheetTitle="Git 操作" onDismiss={close}>
          <div role="menu" aria-label="Git 操作">
            {onOpenAll ? (
              <MenuItem icon="diff" label="查看全部差异" onClick={pick(onOpenAll)} />
            ) : null}
            {lists.length > 0 ? (
              <MenuItem
                icon="collapseAll"
                label={allCollapsed ? "展开全部目录" : "折叠全部目录"}
                onClick={pick(toggleAll)}
              />
            ) : null}
            {onSearch ? <MenuItem icon="search" label="搜索提交" onClick={pick(onSearch)} /> : null}
            <MenuItem
              icon="refresh"
              label="刷新"
              disabled={props.refreshDisabled}
              onClick={pick(props.onRefresh)}
            />
          </div>
        </Popover>
      ) : null}
    </div>
  );
}

export function GitTab(props: { session: Session; active?: boolean }) {
  const { session, active = true } = props;
  const now = useNow(active ? 60_000 : null);
  const closeCompareDiffRef = useRef<() => void>(() => undefined);
  const git = useGitTabState(session, active, () => closeCompareDiffRef.current());
  const compare = useGitCompare({
    sessionId: session.id,
    active,
    graphTick: git.graphTick,
    currentBranch: git.graph?.branch ?? null,
    branches: git.graph?.branches ?? EMPTY_BRANCHES,
    onClearOtherDiffs: git.clearSubDiffs,
  });
  closeCompareDiffRef.current = compare.closeDiff;
  const setPrefs = usePrefs((s) => s.set);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const listRef = useRef<HTMLDivElement | null>(null);
  const moreSentinelRef = useRef<HTMLDivElement | null>(null);
  const searchRowRef = useRef<HTMLDivElement | null>(null);
  const splitGit = useMinWidth(rootRef, SPLIT_GIT_MIN_WIDTH);
  const [sidebarOpen, setSidebarOpen] = useState(true);
  const [searchOpen, setSearchOpen] = useState(false);
  const [subView, setSubView] = useState<GitSubView | null>(null);

  // 同一文件暂存与未暂存各有一条，页签按文件数算。
  const dirtyCount = useMemo(
    () => new Set(git.dirtyFiles.map((f) => f.path)).size,
    [git.dirtyFiles],
  );
  const graphReady = git.graph !== null;
  // 首次读到仓库时定下默认页：有未提交改动先看改动，之后只随用户切换。
  useEffect(() => {
    if (graphReady) setSubView((cur) => cur ?? (dirtyCount > 0 ? "dirty" : "commits"));
  }, [graphReady, dirtyCount]);
  const effectiveView: GitSubView =
    (subView === "dirty" && dirtyCount === 0) || (subView === "compare" && !compare.visible)
      ? "commits"
      : (subView ?? (dirtyCount > 0 ? "dirty" : "commits"));
  // 三个切页共用一个滚动区，各记各的位置。
  const viewTopRef = useRef<Record<GitSubView, number>>({ dirty: 0, commits: 0, compare: 0 });
  useLayoutEffect(() => {
    if (listRef.current) listRef.current.scrollTop = viewTopRef.current[effectiveView];
  }, [effectiveView]);
  const showSearchRow = effectiveView === "commits" && (searchOpen || Boolean(git.searchText));
  const hasMoreCommits = git.rows.length >= git.limit && git.limit < 200;

  useAutoLoadOnScroll({
    enabled:
      effectiveView === "commits" &&
      hasMoreCommits &&
      git.connected &&
      !git.loading &&
      !git.loadMoreError,
    sentinelRef: moreSentinelRef,
    scrollerRef: listRef,
    thresholdPx: 200,
    triggerKey: git.limit,
    onLoadMore: git.loadMore,
  });

  // 外部（对话或文件预览）点提交 SHA 跳入 Git 时，自动切回「提交」页展示展开详情。
  useEffect(() => {
    if (git.commitRequestTick > 0) setSubView("commits");
  }, [git.commitRequestTick]);

  useEffect(() => {
    if (!searchOpen) return;
    const input = searchRowRef.current?.querySelector<HTMLInputElement>("input");
    input?.focus({ preventScroll: true });
  }, [searchOpen]);

  const onSidebarDrag = useSplitPaneDrag({
    containerRef: rootRef,
    cssVar: "--git-sidebar-w",
    min: SIZE.gitSidebar.min,
    max: SIZE.gitSidebar.max,
    reserveRight: DIFF_SAFE_MIN_WIDTH,
    disabled: !splitGit || !sidebarOpen,
    getWidth: () => usePrefs.getState().gitSidebarWidth,
    commitWidth: (gitSidebarWidth) => setPrefs({ gitSidebarWidth }),
  });

  const expandedInGraph = useMemo(
    () => Boolean(git.expandedSha && git.rows.some((r) => r.commit.sha === git.expandedSha)),
    [git.expandedSha, git.rows],
  );
  const standaloneDetail =
    git.expandedSha && !expandedInGraph ? (git.commitDetails.get(git.expandedSha) ?? null) : null;
  const activeDiffEntry = git.activeFileDiff
    ? git.fileDiffCache.get(fileDiffKey(git.activeFileDiff.sha, git.activeFileDiff.path))
    : undefined;
  const showingSub = Boolean(git.dirtyDiff || git.activeFileDiff || compare.activeDiff);
  const compareFileIdx =
    compare.activeDiff && compare.activeDiff.path !== null
      ? compare.files.findIndex((f) => f.path === compare.activeDiff?.path)
      : -1;
  const canStepCompare =
    compare.activeDiff !== null &&
    compare.activeDiff.path !== null &&
    compare.files.length >= 2 &&
    compareFileIdx >= 0;
  const dirtyIdx =
    git.dirtyDiff && git.dirtyDiff.path !== null
      ? git.dirtyFiles.findIndex(
          (f) =>
            f.path === git.dirtyDiff?.path && Boolean(f.staged) === Boolean(git.dirtyDiff?.staged),
        )
      : -1;
  const canStepDirty =
    git.dirtyDiff !== null &&
    git.dirtyDiff.path !== null &&
    git.dirtyFiles.length >= 2 &&
    dirtyIdx >= 0;
  const activeCommitDetail = git.activeFileDiff
    ? git.commitDetails.get(git.activeFileDiff.sha)
    : undefined;
  const commitFileIdx =
    git.activeFileDiff && activeCommitDetail
      ? activeCommitDetail.files.findIndex((f) => f.path === git.activeFileDiff?.path)
      : -1;
  const canStepCommit =
    Boolean(activeCommitDetail) &&
    (activeCommitDetail?.files.length ?? 0) >= 2 &&
    commitFileIdx >= 0;

  const toggleSidebar = () => setSidebarOpen((v) => !v);

  const openDirty = git.openDirtyDiff;
  const openCompare = compare.openDiff;
  const closeCompare = compare.closeDiff;
  const dirtyPath = git.dirtyDiff?.path;
  const dirtyStaged = Boolean(git.dirtyDiff?.staged);
  const dirtyItems = useMemo<GitChangedFileItem[]>(
    () =>
      git.dirtyFiles.map((f) => ({
        key: `${f.path}-${f.staged ? "s" : "u"}`,
        path: f.path,
        status: f.status,
        staged: f.staged,
        additions: f.additions,
        deletions: f.deletions,
        selected: dirtyPath === f.path && dirtyStaged === Boolean(f.staged),
        onSelect: () => {
          closeCompare();
          void openDirty(f);
        },
      })),
    [git.dirtyFiles, dirtyPath, dirtyStaged, closeCompare, openDirty],
  );
  const comparePath = compare.activeDiff?.path;
  const compareItems = useMemo<GitChangedFileItem[]>(
    () =>
      compare.files.map((f) => ({
        key: f.path,
        path: f.path,
        status: f.status,
        additions: f.additions,
        deletions: f.deletions,
        selected: comparePath === f.path,
        canOpenFile: f.status !== "D",
        onSelect: () => void openCompare(f.path),
      })),
    [compare.files, comparePath, openCompare],
  );
  /** 切页时右侧只留属于新页的差异：新列表里有同一个文件就接着看，没有就清空。 */
  const switchView = (next: GitSubView) => {
    setSubView(next);
    // 在「对比」里点开的提交不在当前提交图里时，离开后不带到「提交」页顶部。
    if (effectiveView === "compare" && next !== "compare" && !expandedInGraph) {
      git.setExpandedSha(null);
    }
    const path = dirtyPath ?? git.activeFileDiff?.path ?? comparePath;
    if (!showingSub || next === effectiveView) return;
    // 不带走的提交，也不接着看它的差异。
    const leftBehind = effectiveView === "compare" && !expandedInGraph;
    const commit =
      git.expandedSha && !leftBehind ? git.commitDetails.get(git.expandedSha) : undefined;
    const sameDirty = git.dirtyFiles.find((f) => f.path === path);
    closeCompare();
    git.clearSubDiffs();
    if (next === "dirty" && sameDirty) void openDirty(sameDirty);
    else if (next === "compare" && path && compare.files.some((f) => f.path === path))
      void openCompare(path);
    else if (next === "commits" && path && commit?.files.some((f) => f.path === path))
      git.fetchSingleFileDiff(commit.sha, path);
  };
  const stagedItems = useMemo(() => dirtyItems.filter((f) => f.staged), [dirtyItems]);
  const unstagedItems = useMemo(() => dirtyItems.filter((f) => !f.staged), [dirtyItems]);
  const stagedList = useGitFileList(stagedItems, session.id);
  const unstagedList = useGitFileList(unstagedItems, session.id);
  const dirtyGroups = [
    { label: "已暂存", items: stagedItems, list: stagedList },
    { label: "未暂存", items: unstagedItems, list: unstagedList },
  ].filter((g) => g.items.length > 0);
  const [closedGroups, setClosedGroups] = useState<ReadonlySet<string>>(new Set());
  const toggleGroup = (label: string) =>
    setClosedGroups((prev) => {
      const next = new Set(prev);
      if (!next.delete(label)) next.add(label);
      return next;
    });
  const dirtyTotals = useMemo(
    () =>
      git.dirtyFiles.reduce(
        (sum, f) => ({
          additions: sum.additions + (f.additions ?? 0),
          deletions: sum.deletions + (f.deletions ?? 0),
        }),
        { additions: 0, deletions: 0 },
      ),
    [git.dirtyFiles],
  );
  const currentBranch = git.graph?.branches.find((b) => b.current && !b.remote);
  const headName = git.graph?.branch ?? git.graph?.detached_sha;
  const viewedBranch = git.graph?.branches.find(
    (b) => !b.remote && b.name === git.activeBranchValue,
  );
  // 只在看当前分支时和基线比；基线就是自己的上游时，↑↓ 已经说清楚了。
  const viewingCurrent =
    git.selectedBranch === CURRENT_BRANCH_VALUE || git.selectedBranch === currentBranch?.name;
  const aheadText =
    viewingCurrent && compare.visible && compare.summary?.base_ref !== currentBranch?.upstream
      ? compareText(compare.summary)
      : null;
  const compareList = useGitFileList(compareItems, compare.baseRef ?? "");

  const selectCommitFile = (sha: string, path: string) => {
    compare.closeDiff();
    git.fetchSingleFileDiff(sha, path);
  };

  const diffPane = git.dirtyDiff ? (
    <GitDirtyDiffPane
      sessionId={session.id}
      title={git.dirtyDiff.title}
      path={git.dirtyDiff.path}
      staged={git.dirtyDiff.staged}
      repoPrefix={git.graph?.repo_prefix}
      diff={git.dirtyDiff.diff}
      truncated={git.dirtyDiff.truncated}
      loading={git.loadingDirty}
      error={git.dirtyErr}
      onRetry={() => void git.openDirtyDiff(git.dirtyDiff?.file ?? null)}
      fileIndex={canStepDirty ? dirtyIdx : undefined}
      fileCount={canStepDirty ? git.dirtyFiles.length : undefined}
      embeddedInSplit={splitGit}
      sidebarOpen={sidebarOpen}
      onToggleSidebar={splitGit ? toggleSidebar : undefined}
      onStepFile={
        canStepDirty
          ? (delta) => {
              const next = git.dirtyFiles[dirtyIdx + delta];
              if (next) void git.openDirtyDiff(next);
            }
          : undefined
      }
      onClose={git.closeDirtyDiff}
    />
  ) : git.activeFileDiff ? (
    <GitCommitDetailPane
      sessionId={session.id}
      sha={git.activeFileDiff.sha}
      filePath={git.activeFileDiff.path}
      repoPrefix={git.graph?.repo_prefix}
      diff={activeDiffEntry ? activeDiffEntry.diff : null}
      truncated={Boolean(activeDiffEntry?.truncated)}
      loading={git.loadingFileDiff}
      error={git.fileDiffErr}
      fileIndex={canStepCommit ? commitFileIdx : undefined}
      fileCount={canStepCommit ? activeCommitDetail?.files.length : undefined}
      embeddedInSplit={splitGit}
      sidebarOpen={sidebarOpen}
      onToggleSidebar={splitGit ? toggleSidebar : undefined}
      onStepFile={
        canStepCommit && activeCommitDetail
          ? (delta) => {
              const next = activeCommitDetail.files[commitFileIdx + delta];
              if (next) git.fetchSingleFileDiff(activeCommitDetail.sha, next.path);
            }
          : undefined
      }
      onClose={git.closeActiveFileDiff}
      onRetry={() => {
        if (!git.activeFileDiff) return;
        git.fetchSingleFileDiff(git.activeFileDiff.sha, git.activeFileDiff.path);
      }}
    />
  ) : compare.activeDiff ? (
    <GitDirtyDiffPane
      sessionId={session.id}
      title={compare.activeDiff.title}
      path={compare.activeDiff.path}
      repoPrefix={git.graph?.repo_prefix}
      diff={compare.activeDiff.diff}
      truncated={compare.activeDiff.truncated}
      loading={compare.loadingDiff}
      error={compare.diffErr}
      fileIndex={canStepCompare ? compareFileIdx : undefined}
      fileCount={canStepCompare ? compare.files.length : undefined}
      embeddedInSplit={splitGit}
      sidebarOpen={sidebarOpen}
      onToggleSidebar={splitGit ? toggleSidebar : undefined}
      onStepFile={
        canStepCompare
          ? (delta) => {
              const next = compare.files[compareFileIdx + delta];
              if (next) void compare.openDiff(next.path);
            }
          : undefined
      }
      onRetry={() => {
        if (!compare.activeDiff) return;
        void compare.openDiff(compare.activeDiff.path);
      }}
      onClose={compare.closeDiff}
    />
  ) : null;

  const hideSidebar = splitGit ? !sidebarOpen : showingSub;

  return (
    <div ref={rootRef} className={chrome.root} data-split-git={splitGit ? "true" : undefined}>
      <div className={splitGit ? styles.gitWorkbench : chrome.paneCol}>
        <div
          hidden={hideSidebar}
          className={
            splitGit
              ? `${chrome.root} ${styles.gitRoot} ${styles.gitSidebar}`
              : `${chrome.root} ${styles.gitRoot}`
          }
        >
          <div className={styles.gitHeader}>
            <div className={styles.subTabs} role="tablist" aria-label="Git 视图切换">
              {graphReady
                ? (
                    [
                      {
                        id: "dirty",
                        label: "改动",
                        show: dirtyCount > 0,
                        count: dirtyCount,
                        unit: "个文件",
                      },
                      {
                        id: "commits",
                        label: "提交",
                        show: true,
                        count: git.graph?.total_commits ?? 0,
                        unit: "个",
                      },
                      {
                        id: "compare",
                        label: "对比",
                        show: compare.visible,
                        count: compare.files.length,
                        unit: "个文件",
                      },
                    ] as const
                  )
                    .filter((t) => t.show)
                    .map((t) => (
                      <button
                        key={t.id}
                        type="button"
                        role="tab"
                        aria-selected={effectiveView === t.id}
                        title={t.count > 0 ? `${t.label} ${t.count} ${t.unit}` : undefined}
                        aria-label={t.count > 0 ? `${t.label} ${t.count} ${t.unit}` : undefined}
                        className={
                          effectiveView === t.id
                            ? `${styles.subTab} ${styles.subTabOn}`
                            : styles.subTab
                        }
                        onClick={() => switchView(t.id)}
                      >
                        <span>{t.label}</span>
                        {t.count > 0 ? (
                          <span className={styles.subTabCount}>{tokens(t.count)}</span>
                        ) : null}
                      </button>
                    ))
                : null}
            </div>
            <GitMoreMenu
              active={active && !hideSidebar}
              lists={
                effectiveView === "dirty"
                  ? dirtyGroups.map((g) => g.list)
                  : effectiveView === "compare"
                    ? [compareList]
                    : []
              }
              onOpenAll={
                effectiveView === "dirty"
                  ? () => {
                      closeCompare();
                      void openDirty(null);
                    }
                  : effectiveView === "compare" && compare.files.length > 0
                    ? () => void openCompare(null)
                    : undefined
              }
              onSearch={effectiveView === "commits" ? () => setSearchOpen(true) : undefined}
              refreshDisabled={!git.connected || git.loading}
              onRefresh={git.refreshGraph}
            />
          </div>

          {showSearchRow ? (
            <div
              ref={searchRowRef}
              className={styles.searchRow}
              onBlur={() => {
                if (!git.searchText) setSearchOpen(false);
              }}
              onKeyDown={(e) => {
                if (e.key === "Escape") {
                  e.stopPropagation();
                  if (git.searchText) git.setSearchText("");
                  setSearchOpen(false);
                }
              }}
            >
              <FilterInput
                grow
                variant="box"
                value={git.searchText}
                placeholder="搜索提交或 SHA"
                clearLabel="清空"
                onChange={git.setSearchText}
              />
            </div>
          ) : null}

          <div
            ref={listRef}
            className={`${chrome.paneList} ${styles.list}`}
            onScroll={(e) => {
              viewTopRef.current[effectiveView] = e.currentTarget.scrollTop;
            }}
          >
            {git.loadError ? (
              <PaneError
                text={git.loadError.text}
                onRetry={git.loadError.retry && git.connected ? git.refreshGraph : undefined}
              />
            ) : null}
            {effectiveView === "dirty" ? (
              <>
                <GitInfoLine
                  end={
                    <LineStats
                      additions={dirtyTotals.additions}
                      deletions={dirtyTotals.deletions}
                    />
                  }
                >
                  {headName ? <GitBranchName name={headName} /> : null}
                  <GitSyncState branch={currentBranch} />
                  {stagedItems.length > 0 && unstagedItems.length === 0 ? (
                    <span>已暂存</span>
                  ) : null}
                </GitInfoLine>
                <div className={detailStyles.changeList} data-dirty-files-box="">
                  {dirtyGroups.map((g) => {
                    const tree = (
                      <GitChangedFileTree
                        key={g.label}
                        sessionId={session.id}
                        list={g.list}
                        repoPrefix={git.graph?.repo_prefix}
                      />
                    );
                    return dirtyGroups.length < 2 ? (
                      tree
                    ) : (
                      <GitGroup
                        key={g.label}
                        label={g.label}
                        count={g.items.length}
                        open={!closedGroups.has(g.label)}
                        onToggle={() => toggleGroup(g.label)}
                      >
                        {tree}
                      </GitGroup>
                    );
                  })}
                </div>
              </>
            ) : effectiveView === "compare" ? (
              <GitCompareList
                ahead={compare.summary?.commit_count ?? 0}
                behind={compare.summary?.behind_count ?? 0}
                commits={
                  compare.commits.total > 0 ? (
                    <GitGroup
                      label="提交"
                      count={compare.commits.total}
                      open={compare.commits.open}
                      onToggle={compare.commits.toggle}
                    >
                      <GitCommitList
                        sessionId={session.id}
                        git={git}
                        rows={compare.commits.rows}
                        split={splitGit}
                        now={now}
                        onSelectFile={selectCommitFile}
                      >
                        {compare.commits.error ? (
                          <PaneError
                            text={compare.commits.error}
                            onRetry={git.connected ? compare.commits.retry : undefined}
                          />
                        ) : compare.commits.loading ? (
                          <LoadingSpin />
                        ) : compare.commits.hasMore ? (
                          <div className={styles.moreBar}>
                            <button
                              type="button"
                              className={styles.moreLink}
                              onClick={compare.commits.loadMore}
                            >
                              加载更多
                            </button>
                          </div>
                        ) : null}
                      </GitCommitList>
                    </GitGroup>
                  ) : null
                }
                sessionId={session.id}
                baseRef={compare.baseRef}
                baseGroups={compare.baseGroups}
                onSelectBase={compare.selectBase}
                list={compareList}
                totalCount={compare.files.length}
                totals={compare.totals}
                truncated={compare.summary?.truncated}
                repoPrefix={git.graph?.repo_prefix}
                loading={compare.loadingSummary}
                error={compare.summaryErr}
                onRetry={compare.retrySummary}
              />
            ) : (
              <>
                {graphReady ? (
                  <GitInfoLine>
                    <div className={styles.branchPick}>
                      <SearchableSelect
                        value={git.activeBranchValue}
                        groups={git.branchGroups}
                        sheetTitle="切换分支"
                        wrapOptions
                        searchPlaceholder="搜索分支…"
                        emptyText="没有匹配的分支"
                        onChange={git.selectBranch}
                      />
                    </div>
                    <GitSyncState branch={viewedBranch} />
                    {aheadText ? (
                      <button
                        type="button"
                        className={styles.compareLink}
                        onClick={() => switchView("compare")}
                      >
                        {aheadText}
                      </button>
                    ) : null}
                  </GitInfoLine>
                ) : null}
                {standaloneDetail ? (
                  <GitCommitFilesPanel
                    sessionId={session.id}
                    detail={standaloneDetail}
                    repoPrefix={git.graph?.repo_prefix}
                    now={now}
                    selectedFile={
                      git.activeFileDiff?.sha === standaloneDetail.sha
                        ? git.activeFileDiff.path
                        : null
                    }
                    standalone
                    onSelectFile={(path) => selectCommitFile(standaloneDetail.sha, path)}
                    onClose={() => git.setExpandedSha(null)}
                  />
                ) : git.expandedSha && !expandedInGraph ? (
                  git.loadingCommitSha === git.expandedSha ? (
                    <div className={chrome.paneEmpty}>正在加载提交文件…</div>
                  ) : (
                    <GitCommitError git={git} sha={git.expandedSha} />
                  )
                ) : null}

                {git.loading && git.rows.length === 0 ? (
                  <LoadingSpin />
                ) : git.rows.length === 0 ? (
                  standaloneDetail || !graphReady || git.loadError ? null : (
                    <div className={chrome.paneEmpty}>暂无提交记录</div>
                  )
                ) : (
                  <GitCommitList
                    sessionId={session.id}
                    git={git}
                    rows={git.rows}
                    split={splitGit}
                    now={now}
                    onSelectFile={selectCommitFile}
                  >
                    {hasMoreCommits ? (
                      <div ref={moreSentinelRef} className={styles.moreBar}>
                        {git.loading ? (
                          <span className={styles.moreHint}>
                            <Icon name="spin" size={12} spin />
                            加载中…
                          </span>
                        ) : git.loadMoreError ? (
                          <PaneError
                            text={git.loadMoreError}
                            onRetry={git.connected ? git.loadMore : undefined}
                          />
                        ) : (
                          <button
                            type="button"
                            className={styles.moreLink}
                            disabled={!git.connected}
                            onClick={git.loadMore}
                          >
                            加载更多
                          </button>
                        )}
                      </div>
                    ) : null}
                  </GitCommitList>
                )}
              </>
            )}
          </div>
        </div>

        {splitGit && sidebarOpen ? (
          <div
            className={chrome.splitDrag}
            role="separator"
            aria-orientation="vertical"
            aria-label="调整提交列表宽度"
            onPointerDown={onSidebarDrag}
          />
        ) : null}

        <div hidden={!splitGit && !showingSub} className={styles.gitDiffArea}>
          {diffPane ??
            (splitGit ? (
              <div className={styles.gitEmptyDiff} data-git-empty="">
                <Icon name="branch" size={20} className={styles.gitEmptyIcon} />
                {!sidebarOpen ? (
                  <button type="button" className={styles.moreLink} onClick={toggleSidebar}>
                    展开列表
                  </button>
                ) : null}
              </div>
            ) : null)}
        </div>
      </div>
    </div>
  );
}
