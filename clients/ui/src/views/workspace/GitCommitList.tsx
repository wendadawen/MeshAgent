// Git 提交行列表：「提交」页与「对比」页共用，点开就地展开改动文件。

import type { ReactNode } from "react";
import { relAgo, relCompact } from "../../lib/format";
import { CommitContinuationRail, CommitRail, GitCommitFilesPanel } from "./GitCommitDetail";
import { PaneError } from "./fileReviewHelpers";
import { compactCommitRefs, type GraphRow } from "./gitGraph";
import type { useGitTabState } from "./useGitTabState";
import styles from "./GitTab.module.css";

type GitState = ReturnType<typeof useGitTabState>;

/** 展开某个提交失败时的原处报错。 */
export function GitCommitError({ git, sha }: { git: GitState; sha: string }) {
  const failed = git.commitError;
  return failed?.sha === sha ? (
    <PaneError text={failed.text} onRetry={() => void git.openCommit(sha, failed.file)} />
  ) : null;
}

export function GitCommitList(props: {
  sessionId: string;
  git: GitState;
  rows: readonly GraphRow[];
  split: boolean;
  now: number;
  onSelectFile: (sha: string, path: string) => void;
  children?: ReactNode;
}) {
  const { sessionId, git, rows, split, now, onSelectFile } = props;
  const manyAuthors = new Set(rows.map((r) => r.commit.author)).size > 1;
  return (
    <div className={styles.commitCard}>
      {rows.map((row) => {
        const { commit } = row;
        const age = relAgo(commit.timestamp, now);
        const summary = [commit.short_sha, commit.author, age].join(" · ");
        const isExpanded = git.expandedSha === commit.sha;
        const expandedDetail = isExpanded ? git.commitDetails.get(commit.sha) : undefined;
        const compactRefs = compactCommitRefs(commit.refs);
        // 宽屏左栏已由顶栏标明当前分支，行内仅在存在其他分支或标签时展示，避免长分支名挤碎提交标题。
        const inlineRef =
          split && compactRefs.length > 0
            ? (compactRefs.find(
                (r) =>
                  r.label !== git.activeBranchValue &&
                  r.label !== `HEAD -> ${git.activeBranchValue}`,
              ) ?? null)
            : null;
        const showAuthor = manyAuthors && !isExpanded;
        return (
          <div key={commit.sha} className={styles.commitItem}>
            <button
              type="button"
              className={
                isExpanded ? `${styles.commitRow} ${styles.commitRowOpen}` : styles.commitRow
              }
              aria-expanded={isExpanded}
              title={[
                commit.message,
                summary,
                ...(commit.unpushed ? ["未推送"] : []),
                ...commit.refs,
              ].join("\n")}
              onClick={() => void git.openCommit(commit.sha, undefined, true)}
            >
              <CommitRail row={row} compact={split} />
              <div className={styles.commitContent}>
                <div className={styles.commitMain}>
                  <span className={styles.commitHead}>
                    <span className={styles.commitText}>{commit.message}</span>
                    {showAuthor ? (
                      <span className={styles.commitAuthor}>{commit.author}</span>
                    ) : null}
                  </span>
                  {inlineRef ? (
                    <span className={styles.refInline} title={inlineRef.title}>
                      {inlineRef.label}
                    </span>
                  ) : null}
                  <span className={styles.commitAge}>{relCompact(commit.timestamp, now)}</span>
                </div>
                {!split && compactRefs.length > 0 ? (
                  <div className={styles.refRow}>
                    {compactRefs.map((ref) => (
                      <span key={ref.key} className={styles.refPill} title={ref.title}>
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
                    sessionId={sessionId}
                    detail={expandedDetail}
                    repoPrefix={git.graph?.repo_prefix}
                    now={now}
                    rowSubject={commit.message}
                    selectedFile={
                      git.activeFileDiff?.sha === expandedDetail.sha
                        ? git.activeFileDiff.path
                        : null
                    }
                    onSelectFile={(path) => onSelectFile(expandedDetail.sha, path)}
                  />
                ) : git.loadingCommitSha === commit.sha ? (
                  <div className={styles.expandedLoading}>正在读取变更文件…</div>
                ) : (
                  <GitCommitError git={git} sha={commit.sha} />
                )}
              </div>
            ) : null}
          </div>
        );
      })}
      {props.children}
    </div>
  );
}
