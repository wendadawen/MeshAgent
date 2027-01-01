// 工作区「Git」标签页：窄屏单栏下钻，宽屏（≥760px）自动切为仿 VS Code「左紧凑提交图谱 + 右实时对照 Diff」双栏工作台。

import { useEffect, useMemo, useRef, useState } from "react";
import { useAutoLoadOnScroll, useMinWidth } from "../../components/asyncHooks";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { SearchableSelect } from "../../components/SearchableSelect";
import { relAgo } from "../../lib/format";
import { SIZE, usePrefs } from "../../state/prefs";
import type { GitBranchInfo, Session } from "../../state/types";
import { useNow, useSplitPaneDrag } from "../hooks";
import { FilterInput } from "../../components/FilterInput";
import {
  CommitContinuationRail,
  CommitRail,
  GitBranchDiffBox,
  GitCommitFilesPanel,
  GitDirtyFilesBox,
} from "./GitCommitDetail";
import { GitCommitDetailPane, GitDirtyDiffPane } from "./GitDiffPanes";
import { compactCommitRefs } from "./gitGraph";
import { useGitBranchDiff } from "./useGitBranchDiff";
import { fileDiffKey, useGitTabState } from "./useGitTabState";
import styles from "./GitTab.module.css";
import chrome from "./workspaceChrome.module.css";

const SPLIT_GIT_MIN_WIDTH = 760;
const DIFF_SAFE_MIN_WIDTH = 340;
const EMPTY_BRANCHES: readonly GitBranchInfo[] = [];

type GitSubView = "commits" | "dirty" | "branch";

export function GitTab(props: { session: Session; active?: boolean }) {
  const { session, active = true } = props;
  const now = useNow(active ? 60_000 : null);
  const closeBranchDiffRef = useRef<() => void>(() => undefined);
  const git = useGitTabState(session, active, () => closeBranchDiffRef.current());
  const branchDiff = useGitBranchDiff({
    sessionId: session.id,
    active,
    graphTick: git.graphTick,
    currentBranch: git.graph?.branch ?? null,
    branches: git.graph?.branches ?? EMPTY_BRANCHES,
    onClearOtherDiffs: git.clearSubDiffs,
  });
  closeBranchDiffRef.current = branchDiff.closeDiff;
  const setPrefs = usePrefs((s) => s.set);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const listRef = useRef<HTMLDivElement | null>(null);
  const moreSentinelRef = useRef<HTMLDivElement | null>(null);
  const searchRowRef = useRef<HTMLDivElement | null>(null);
  const splitGit = useMinWidth(rootRef, SPLIT_GIT_MIN_WIDTH);
  const [sidebarOpen, setSidebarOpen] = useState(true);
  const [searchOpen, setSearchOpen] = useState(false);
  const [subView, setSubView] = useState<GitSubView>("commits");

  const dirtyCount = git.dirtyFiles.length;
  const branchTotalCount = branchDiff.files.length;
  const showSubTabs = dirtyCount > 0 || branchDiff.visible;
  const effectiveView: GitSubView =
    subView === "dirty" && dirtyCount === 0
      ? "commits"
      : subView === "branch" && !branchDiff.visible
        ? "commits"
        : subView;
  const showSearchRow = effectiveView === "commits" && (searchOpen || Boolean(git.searchText));
  const hasMoreCommits = git.rows.length >= git.limit && git.limit < 200;

  useAutoLoadOnScroll({
    enabled:
      effectiveView === "commits" &&
      hasMoreCommits &&
      git.connected &&
      !git.loading &&
      !git.loadMoreFailed,
    sentinelRef: moreSentinelRef,
    scrollerRef: listRef,
    thresholdPx: 200,
    triggerKey: git.limit,
    onLoadMore: git.loadMore,
  });

  useEffect(() => {
    setSubView("commits");
    setSearchOpen(false);
  }, [session.id]);

  // 外部（对话或文件预览）点提交 SHA 跳入 Git 时，自动切回「提交」页展示展开详情。
  useEffect(() => {
    if (git.expandedSha) setSubView("commits");
  }, [git.expandedSha]);

  useEffect(() => {
    if (!searchOpen) return;
    const input = searchRowRef.current?.querySelector<HTMLInputElement>("input");
    input?.focus({ preventScroll: true });
  }, [searchOpen]);

  const toggleSearch = () => {
    if (showSearchRow) {
      if (git.searchText) git.setSearchText("");
      setSearchOpen(false);
    } else {
      setSubView("commits");
      setSearchOpen(true);
    }
  };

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
  const showingSub = Boolean(git.dirtyDiff || git.activeFileDiff || branchDiff.activeDiff);
  const branchFileIdx =
    branchDiff.activeDiff && branchDiff.activeDiff.path !== null
      ? branchDiff.files.findIndex((f) => f.path === branchDiff.activeDiff?.path)
      : -1;
  const canStepBranch =
    branchDiff.activeDiff !== null &&
    branchDiff.activeDiff.path !== null &&
    branchDiff.files.length >= 2 &&
    branchFileIdx >= 0;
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

  const diffPane = git.dirtyDiff ? (
    <GitDirtyDiffPane
      sessionId={session.id}
      title={git.dirtyDiff.title}
      path={git.dirtyDiff.path}
      staged={git.dirtyDiff.staged}
      repoPrefix={git.graph?.repo_prefix}
      diff={git.dirtyDiff.diff}
      truncated={git.dirtyDiff.truncated}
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
  ) : branchDiff.activeDiff ? (
    <GitDirtyDiffPane
      sessionId={session.id}
      title={branchDiff.activeDiff.title}
      path={branchDiff.activeDiff.path}
      repoPrefix={git.graph?.repo_prefix}
      diff={branchDiff.activeDiff.diff}
      truncated={branchDiff.activeDiff.truncated}
      loading={branchDiff.loadingDiff}
      error={branchDiff.diffErr}
      fileIndex={canStepBranch ? branchFileIdx : undefined}
      fileCount={canStepBranch ? branchDiff.files.length : undefined}
      embeddedInSplit={splitGit}
      sidebarOpen={sidebarOpen}
      onToggleSidebar={splitGit ? toggleSidebar : undefined}
      onStepFile={
        canStepBranch
          ? (delta) => {
              const next = branchDiff.files[branchFileIdx + delta];
              if (next) void branchDiff.openDiff(next.path);
            }
          : undefined
      }
      onRetry={() => {
        if (!branchDiff.activeDiff) return;
        void branchDiff.openDiff(branchDiff.activeDiff.path);
      }}
      onClose={branchDiff.closeDiff}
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
          <div className={`${chrome.paneHeader} ${styles.gitHeader}`}>
            <div className={styles.branchSelect}>
              <SearchableSelect
                value={git.activeBranchValue}
                groups={git.branchGroups}
                icon="branch"
                sheetTitle="切换分支"
                wide
                wrapOptions
                searchPlaceholder="搜索分支…"
                emptyText="没有匹配的分支"
                onChange={git.selectBranch}
              />
            </div>
            <div className={chrome.inlineActs}>
              <IconButton
                size="sm"
                title={showSearchRow ? "收起搜索" : "搜索提交"}
                aria-label="搜索提交"
                active={showSearchRow}
                aria-pressed={showSearchRow}
                onClick={toggleSearch}
              >
                <Icon name="search" size={14} />
              </IconButton>
              <IconButton
                size="sm"
                title="刷新"
                disabled={!git.connected || git.loading}
                onClick={git.refreshGraph}
              >
                <Icon name="refresh" size={14} />
              </IconButton>
            </div>
          </div>

          {showSubTabs ? (
            <div className={styles.subTabs} role="tablist" aria-label="Git 视图切换">
              {(
                [
                  { id: "commits", label: "提交", show: true },
                  {
                    id: "dirty",
                    label: "改动",
                    show: dirtyCount > 0,
                    dot: true,
                    count: dirtyCount,
                  },
                  {
                    id: "branch",
                    label: "分支",
                    show: branchDiff.visible,
                    count:
                      !branchDiff.loadingSummary && branchTotalCount > 0 ? branchTotalCount : 0,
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
                    className={
                      effectiveView === t.id ? `${styles.subTab} ${styles.subTabOn}` : styles.subTab
                    }
                    onClick={() => setSubView(t.id)}
                  >
                    {"dot" in t && t.dot ? (
                      <span className={styles.subTabDot} aria-hidden="true" />
                    ) : null}
                    <span>{t.label}</span>
                    {"count" in t && t.count > 0 ? (
                      <span className={styles.subTabCount}>{t.count}</span>
                    ) : null}
                  </button>
                ))}
            </div>
          ) : null}

          {showSearchRow ? (
            <div
              ref={searchRowRef}
              className={styles.searchRow}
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

          <div ref={listRef} className={`${chrome.paneList} ${styles.list}`}>
            {!splitGit && git.loadingDirty ? (
              <div className={chrome.paneEmpty}>正在加载…</div>
            ) : null}

            {effectiveView === "dirty" ? (
              <GitDirtyFilesBox
                sessionId={session.id}
                files={git.dirtyFiles}
                totalCount={dirtyCount}
                repoPrefix={git.graph?.repo_prefix}
                selectedPath={git.dirtyDiff?.path ?? null}
                selectedStaged={git.dirtyDiff?.staged}
                onOpenDiff={(file) => {
                  branchDiff.closeDiff();
                  void git.openDirtyDiff(file);
                }}
              />
            ) : effectiveView === "branch" ? (
              <GitBranchDiffBox
                sessionId={session.id}
                baseRef={branchDiff.baseRef}
                baseGroups={branchDiff.baseGroups}
                onSelectBase={branchDiff.selectBase}
                files={branchDiff.files}
                totalCount={branchTotalCount}
                totals={branchDiff.totals}
                truncated={branchDiff.summary?.truncated}
                repoPrefix={git.graph?.repo_prefix}
                selectedPath={branchDiff.activeDiff?.path ?? null}
                loading={branchDiff.loadingSummary}
                error={branchDiff.summaryErr}
                onOpenDiff={(filePath) => void branchDiff.openDiff(filePath)}
                onRetry={branchDiff.retrySummary}
              />
            ) : (
              <>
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
                    onSelectFile={(path) => {
                      branchDiff.closeDiff();
                      git.fetchSingleFileDiff(standaloneDetail.sha, path);
                    }}
                    onClose={() => git.setExpandedSha(null)}
                  />
                ) : git.expandedSha &&
                  !expandedInGraph &&
                  git.loadingCommitSha === git.expandedSha ? (
                  <div className={chrome.paneEmpty}>正在加载提交文件…</div>
                ) : null}

                {git.loading && git.rows.length === 0 ? (
                  <div className={chrome.paneEmpty}>正在读取 Git…</div>
                ) : git.rows.length === 0 ? (
                  standaloneDetail ? null : (
                    <div className={chrome.paneEmpty}>暂无提交记录</div>
                  )
                ) : (
                  <div className={styles.commitCard}>
                    {git.rows.map((row) => {
                      const { commit } = row;
                      const age = relAgo(commit.timestamp, now);
                      const summary = [commit.short_sha, commit.author, age].join(" · ");
                      const isExpanded = git.expandedSha === commit.sha;
                      const expandedDetail = isExpanded
                        ? git.commitDetails.get(commit.sha)
                        : undefined;
                      const compactRefs = compactCommitRefs(commit.refs);
                      // 宽屏左栏已由顶栏标明当前分支，行内仅在存在其他分支或标签时展示，避免长分支名挤碎提交标题。
                      const inlineRef =
                        splitGit && compactRefs.length > 0
                          ? (compactRefs.find(
                              (r) =>
                                r.label !== git.activeBranchValue &&
                                r.label !== `HEAD -> ${git.activeBranchValue}`,
                            ) ?? null)
                          : null;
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
                            onClick={() => void git.openCommit(commit.sha, undefined, true)}
                          >
                            <CommitRail row={row} compact={splitGit} />
                            <div className={styles.commitContent}>
                              <div className={styles.commitMain}>
                                <span className={styles.commitText}>{commit.message}</span>
                                {inlineRef ? (
                                  <span className={styles.refInline} title={inlineRef.title}>
                                    {inlineRef.label}
                                  </span>
                                ) : null}
                                <span className={styles.commitMeta}>
                                  {commit.author} · {age}
                                </span>
                                <Icon
                                  name={isExpanded ? "chevD" : "chevR"}
                                  size={12}
                                  className={styles.commitChev}
                                />
                              </div>
                              {!splitGit && compactRefs.length > 0 ? (
                                <div className={styles.refRow}>
                                  {compactRefs.map((ref) => (
                                    <span
                                      key={ref.key}
                                      className={styles.refPill}
                                      title={ref.title}
                                    >
                                      <span className={styles.refPillText}>{ref.label}</span>
                                      {ref.remote ? (
                                        <span className={styles.refPillRemote}>{ref.remote}</span>
                                      ) : null}
                                    </span>
                                  ))}
                                </div>
                              ) : null}
                            </div>
                          </button>

                          {isExpanded ? (
                            <div className={styles.expandedWrap}>
                              <CommitContinuationRail row={row} />
                              {expandedDetail ? (
                                <GitCommitFilesPanel
                                  sessionId={session.id}
                                  detail={expandedDetail}
                                  repoPrefix={git.graph?.repo_prefix}
                                  now={now}
                                  compact={splitGit}
                                  rowSubject={commit.message}
                                  selectedFile={
                                    git.activeFileDiff?.sha === expandedDetail.sha
                                      ? git.activeFileDiff.path
                                      : null
                                  }
                                  onSelectFile={(path) => {
                                    branchDiff.closeDiff();
                                    git.fetchSingleFileDiff(expandedDetail.sha, path);
                                  }}
                                />
                              ) : git.loadingCommitSha === commit.sha ? (
                                <div className={styles.expandedLoading}>正在读取变更文件…</div>
                              ) : null}
                            </div>
                          ) : null}
                        </div>
                      );
                    })}
                    {hasMoreCommits ? (
                      <div ref={moreSentinelRef} className={styles.moreBar}>
                        {git.loading ? (
                          <span className={styles.moreHint}>
                            <Icon name="spin" size={12} spin />
                            加载中…
                          </span>
                        ) : git.loadMoreFailed ? (
                          <button
                            type="button"
                            className={styles.moreRetry}
                            disabled={!git.connected}
                            onClick={git.loadMore}
                          >
                            加载失败，点击重试
                          </button>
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
                  </div>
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
              git.loadingDirty ? (
                <div className={chrome.paneEmpty}>正在加载 Diff…</div>
              ) : (
                <div className={styles.gitEmptyDiff} data-git-empty="">
                  <Icon name="branch" size={20} className={styles.gitEmptyIcon} />
                  {!sidebarOpen ? (
                    <button type="button" className={styles.moreLink} onClick={toggleSidebar}>
                      展开列表
                    </button>
                  ) : null}
                </div>
              )
            ) : null)}
        </div>
      </div>
    </div>
  );
}
