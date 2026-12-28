// 工作区「Git」标签页（只读增强）：完整分支名展示、未提交改动、提交搜索、无缝拓扑图、仿 VSCode 点选提交先展文件列表再按需看单文件 Diff。

import { useMemo } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { SearchableSelect } from "../../components/SearchableSelect";
import { relAgo } from "../../lib/format";
import type { Session } from "../../state/types";
import { useNow } from "../hooks";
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

export function GitTab(props: { session: Session; active?: boolean }) {
  const { session, active = true } = props;
  const now = useNow(active ? 60_000 : null);
  const git = useGitTabState(session, active);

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

  return (
    <>
      {git.dirtyDiff ? (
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
      ) : null}

      <div hidden={showingSub} className={`${chrome.root} ${styles.gitRoot}`}>
        <div className={`${chrome.paneHeader} ${styles.gitHeader}`}>
          <div className={styles.branchSelect}>
            <SearchableSelect
              value={git.selectedBranch}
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
          <FilterInput
            variant="box"
            className={styles.searchInput}
            value={git.searchText}
            placeholder="搜索提交或 SHA"
            clearLabel="清空"
            onChange={git.setSearchText}
          />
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

        <div className={`${chrome.paneList} ${styles.list}`}>
          {git.dirtyOpen && git.graph && git.graph.dirty_files.length > 0 ? (
            <GitDirtyFilesBox
              sessionId={session.id}
              files={git.visibleDirtyFiles}
              totalCount={git.graph.dirty_files.length}
              repoPrefix={git.graph.repo_prefix}
              filter={git.dirtyFilter}
              onFilterChange={git.setDirtyFilter}
              onOpenDiff={(file) => void git.openDirtyDiff(file)}
            />
          ) : null}

          {git.loadingDirty ? <div className={chrome.paneEmpty}>正在加载…</div> : null}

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
                      <div className={styles.expandedWrap}>
                        <CommitContinuationRail row={row} />
                        {expandedDetail ? (
                          <GitCommitFilesPanel
                            sessionId={session.id}
                            detail={expandedDetail}
                            repoPrefix={git.graph?.repo_prefix}
                            now={now}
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
                  <Button size="xs" disabled={!git.connected || git.loading} onClick={git.loadMore}>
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
