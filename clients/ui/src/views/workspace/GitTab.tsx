// 工作区「Git」标签页：窄屏单栏下钻，宽屏（≥760px）自动切为仿 VS Code「左紧凑提交图谱 + 右实时对照 Diff」双栏工作台。

import { useMemo, useRef, useState } from "react";
import { useElementWidth } from "../../components/asyncHooks";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { SearchableSelect } from "../../components/SearchableSelect";
import { relAgo } from "../../lib/format";
import { SIZE, usePrefs } from "../../state/prefs";
import type { Session } from "../../state/types";
import { useNow, useSplitPaneDrag } from "../hooks";
import { FilterInput } from "../../components/FilterInput";
import {
  CommitContinuationRail,
  CommitRail,
  GitCommitFilesPanel,
  GitDirtyFilesBox,
} from "./GitCommitDetail";
import { GitCommitDetailPane, GitDirtyDiffPane } from "./GitDiffPanes";
import { fileDiffKey, useGitTabState } from "./useGitTabState";
import styles from "./GitTab.module.css";
import chrome from "./workspaceChrome.module.css";

const SPLIT_GIT_MIN_WIDTH = 760;
const DIFF_SAFE_MIN_WIDTH = 340;

export function GitTab(props: { session: Session; active?: boolean }) {
  const { session, active = true } = props;
  const now = useNow(active ? 60_000 : null);
  const git = useGitTabState(session, active);
  const setPrefs = usePrefs((s) => s.set);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const containerWidth = useElementWidth(rootRef);
  const [sidebarOpen, setSidebarOpen] = useState(true);

  const splitGit = containerWidth >= SPLIT_GIT_MIN_WIDTH;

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
  const showingSub = Boolean(git.dirtyDiff || git.activeFileDiff);
  const dirtyIdx =
    git.dirtyDiff && git.dirtyDiff.path !== null
      ? git.visibleDirtyFiles.findIndex(
          (f) =>
            f.path === git.dirtyDiff?.path && Boolean(f.staged) === Boolean(git.dirtyDiff?.staged),
        )
      : -1;
  const canStepDirty =
    git.dirtyDiff !== null &&
    git.dirtyDiff.path !== null &&
    git.visibleDirtyFiles.length >= 2 &&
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
      fileCount={canStepDirty ? git.visibleDirtyFiles.length : undefined}
      embeddedInSplit={splitGit}
      sidebarOpen={sidebarOpen}
      onToggleSidebar={splitGit ? toggleSidebar : undefined}
      onStepFile={
        canStepDirty
          ? (delta) => {
              const next = git.visibleDirtyFiles[dirtyIdx + delta];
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
  ) : null;

  const hideSidebar = splitGit ? !sidebarOpen : showingSub;

  return (
    <div ref={rootRef} className={chrome.root} data-split-git={splitGit ? "true" : undefined}>
      <div className={splitGit ? styles.gitWorkbench : styles.gitSinglePane}>
        <div
          hidden={hideSidebar}
          className={
            splitGit
              ? `${chrome.root} ${styles.gitRoot} ${styles.gitSidebar}`
              : `${chrome.root} ${styles.gitRoot}`
          }
        >
          <div className={`${chrome.paneHeader} ${styles.gitHeader}`}>
            <div className={styles.headerTop}>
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
              {git.graph && git.graph.dirty_files.length > 0 ? (
                <button
                  type="button"
                  className={
                    git.dirtyOpen ? `${styles.dirtyChip} ${styles.dirtyChipOn}` : styles.dirtyChip
                  }
                  onClick={git.toggleDirtyOpen}
                >
                  {git.graph.dirty_files.length} 项未提交
                </button>
              ) : null}
              <IconButton
                title="刷新"
                disabled={!git.connected || git.loading}
                onClick={git.refreshGraph}
              >
                <Icon name="refresh" size={14} />
              </IconButton>
            </div>
            <FilterInput
              variant="box"
              className={styles.searchInput}
              value={git.searchText}
              placeholder="搜索提交或 SHA"
              clearLabel="清空"
              onChange={git.setSearchText}
            />
          </div>

          <div className={`${chrome.paneList} ${styles.list}`}>
            {git.dirtyOpen && git.graph && git.graph.dirty_files.length > 0 ? (
              <GitDirtyFilesBox
                sessionId={session.id}
                files={git.visibleDirtyFiles}
                totalCount={git.graph.dirty_files.length}
                repoPrefix={git.graph.repo_prefix}
                selectedPath={git.dirtyDiff?.path ?? null}
                selectedStaged={git.dirtyDiff?.staged}
                filter={git.dirtyFilter}
                onFilterChange={git.setDirtyFilter}
                onOpenDiff={(file) => void git.openDirtyDiff(file)}
              />
            ) : null}

            {!splitGit && git.loadingDirty ? (
              <div className={chrome.paneEmpty}>正在加载…</div>
            ) : null}

            {standaloneDetail ? (
              <GitCommitFilesPanel
                sessionId={session.id}
                detail={standaloneDetail}
                repoPrefix={git.graph?.repo_prefix}
                now={now}
                selectedFile={
                  git.activeFileDiff?.sha === standaloneDetail.sha ? git.activeFileDiff.path : null
                }
                filter={git.detailFileFilter}
                standalone
                onFilterChange={git.setDetailFileFilter}
                onSelectFile={(path) => git.fetchSingleFileDiff(standaloneDetail.sha, path)}
                onClose={() => git.setExpandedSha(null)}
              />
            ) : git.expandedSha && !expandedInGraph && git.loadingCommitSha === git.expandedSha ? (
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
                  const expandedDetail = isExpanded ? git.commitDetails.get(commit.sha) : undefined;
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
                            {splitGit && commit.refs.length > 0 ? (
                              <span className={styles.refInline} title={commit.refs.join(", ")}>
                                {commit.refs[0]}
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
                          {!splitGit && commit.refs.length > 0 ? (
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
                              filter={git.detailFileFilter}
                              onFilterChange={git.setDetailFileFilter}
                              onSelectFile={(path) =>
                                git.fetchSingleFileDiff(expandedDetail.sha, path)
                              }
                            />
                          ) : git.loadingCommitSha === commit.sha ? (
                            <div className={styles.expandedLoading}>正在读取变更文件…</div>
                          ) : null}
                        </div>
                      ) : null}
                    </div>
                  );
                })}
                {git.rows.length >= git.limit && git.limit < 200 ? (
                  <div className={styles.moreBar}>
                    <Button
                      size="xs"
                      disabled={!git.connected || git.loading}
                      onClick={git.loadMore}
                    >
                      加载更多
                    </Button>
                  </div>
                ) : null}
              </div>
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
                <div className={styles.gitEmptyDiff}>
                  <span className={styles.gitEmptyIcon}>
                    <Icon name="branch" size={20} />
                  </span>
                  <p className={styles.gitEmptyText}>从左侧选择未提交改动或提交文件查看 Diff</p>
                  <div className={styles.gitEmptyActions}>
                    {!sidebarOpen ? (
                      <Button size="xs" onClick={toggleSidebar}>
                        展开提交列表
                      </Button>
                    ) : null}
                    {git.graph && git.graph.dirty_files.length > 0 ? (
                      <Button size="xs" onClick={() => void git.openDirtyDiff(null)}>
                        查看全部未提交改动
                      </Button>
                    ) : null}
                  </div>
                </div>
              )
            ) : null)}
        </div>
      </div>
    </div>
  );
}
