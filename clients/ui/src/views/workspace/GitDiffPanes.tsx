// Git 单文件提交差异视图与未提交差异视图（从 GitCommitDetail.tsx 拆出保持单文件精简）。

import { memo, useCallback, useEffect, useState } from "react";
import { DiffLines, type DiffLineClickInfo } from "../../components/DiffLines";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import { nextLineSelection, type LineSelection } from "../../state/reviewAnnotations";
import { toast } from "../../state/store";
import { copyText, insertToComposer, openWorkspaceDir, openWorkspaceFile } from "../../state/ui";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { formatFileMention } from "../../lib/format";
import { PathBreadcrumbs } from "./PathBreadcrumbs";
import { ReviewBatchDock, ReviewSelectionBar } from "./ReviewQuoteBar";
import styles from "./GitCommitDetail.module.css";
import chrome from "./workspaceChrome.module.css";

function useGitDiffSelection(sessionId: string, repoPrefix: string | undefined, resetKey: string) {
  const [selection, setSelection] = useState<{ range: LineSelection; rawPath: string } | null>(
    null,
  );

  useEffect(() => {
    setSelection(null);
  }, [sessionId, repoPrefix, resetKey]);

  const handleLineClick = useCallback(
    (info: DiffLineClickInfo) => {
      const wsPath = repoPathToWorkspacePath(info.filePath, repoPrefix);
      setSelection((prev) => {
        // 多文件 Diff 跨文件 Shift+点击不合并选区，重置为目标文件当前行。
        const sameFile = Boolean(prev && prev.rawPath === info.filePath);
        const next = nextLineSelection(
          sameFile ? (prev?.range ?? null) : null,
          wsPath,
          info.line,
          sameFile && info.shiftKey,
        );
        return next ? { range: next, rawPath: info.filePath } : null;
      });
    },
    [repoPrefix],
  );

  const handleOpenFile = useCallback(
    (targetPath: string) =>
      openWorkspaceFile(sessionId, repoPathToWorkspacePath(targetPath, repoPrefix)),
    [sessionId, repoPrefix],
  );

  const handleQuoteFile = useCallback(
    (targetPath: string) => {
      const mention = formatFileMention(repoPathToWorkspacePath(targetPath, repoPrefix));
      insertToComposer(sessionId, mention);
      toast(`已插入引用 ${mention}`, "check");
    },
    [sessionId, repoPrefix],
  );

  return { selection, setSelection, handleLineClick, handleOpenFile, handleQuoteFile };
}

export const GitDirtyDiffPane = memo(function GitDirtyDiffPane(props: {
  sessionId: string;
  title: string;
  path: string | null;
  staged?: boolean;
  repoPrefix?: string;
  diff: string;
  truncated: boolean;
  onClose: () => void;
}) {
  const { sessionId, path, staged, repoPrefix, diff, truncated } = props;
  const { selection, setSelection, handleLineClick, handleOpenFile, handleQuoteFile } =
    useGitDiffSelection(sessionId, repoPrefix, `${path ?? ""}\0${diff}`);

  return (
    <div className={chrome.root}>
      <div className={chrome.paneHeader}>
        <IconButton title="返回" onClick={props.onClose}>
          <Icon name="back" size={14} />
        </IconButton>
        <PathBreadcrumbs
          path={props.title}
          onSelectDir={
            path && props.title === path && !repoPrefix
              ? (dir) => openWorkspaceDir(sessionId, dir)
              : undefined
          }
        />
        {staged ? <Tag accent>已暂存</Tag> : null}
        {path ? (
          <>
            <Button size="xs" onClick={() => handleOpenFile(path)}>
              打开文件
            </Button>
            <Button size="xs" onClick={() => handleQuoteFile(path)}>
              引用
            </Button>
          </>
        ) : null}
      </div>
      {selection ? (
        <ReviewSelectionBar
          sessionId={sessionId}
          selection={selection.range}
          onClear={() => setSelection(null)}
        />
      ) : null}
      <div className={styles.detailBody}>
        {truncated ? <div className={styles.sectionLabel}>前 256 KB</div> : null}
        {diff ? (
          <DiffLines
            diff={diff}
            filePath={path ?? ""}
            selectable
            selectedRange={
              selection
                ? {
                    filePath: selection.rawPath,
                    startLine: selection.range.startLine,
                    endLine: selection.range.endLine,
                  }
                : null
            }
            onLineClick={handleLineClick}
            onOpenFile={handleOpenFile}
          />
        ) : (
          <div className={chrome.paneEmpty}>无文本差异</div>
        )}
      </div>
      <ReviewBatchDock sessionId={sessionId} />
    </div>
  );
});

/** 单个提交文件的差异详情页：按需加载单文件 Diff，支持选行批注、跳转原文件与返回已展开的提交列表。 */
export const GitCommitDetailPane = memo(function GitCommitDetailPane(props: {
  sessionId: string;
  sha: string;
  filePath: string;
  repoPrefix?: string;
  diff: string | null;
  truncated: boolean;
  loading: boolean;
  error: string | null;
  onClose: () => void;
  onRetry?: () => void;
}) {
  const { sessionId, sha, filePath, repoPrefix, diff, truncated, loading, error } = props;
  const { selection, setSelection, handleLineClick, handleOpenFile, handleQuoteFile } =
    useGitDiffSelection(sessionId, repoPrefix, `${sha}\0${filePath}\0${diff ?? ""}`);

  return (
    <div className={chrome.root}>
      <div className={chrome.paneHeader}>
        <IconButton title="返回" onClick={props.onClose}>
          <Icon name="back" size={14} />
        </IconButton>
        <PathBreadcrumbs
          path={filePath}
          onSelectDir={!repoPrefix ? (dir) => openWorkspaceDir(sessionId, dir) : undefined}
        />
        <button
          type="button"
          className={styles.detailSha}
          title="复制完整 SHA"
          onClick={() => copyText(sha, "已复制 SHA")}
        >
          {sha.slice(0, 8)}
        </button>
        <Button size="xs" onClick={() => handleOpenFile(filePath)}>
          打开文件
        </Button>
        <Button size="xs" onClick={() => handleQuoteFile(filePath)}>
          引用
        </Button>
      </div>
      {selection ? (
        <ReviewSelectionBar
          sessionId={sessionId}
          selection={selection.range}
          onClear={() => setSelection(null)}
        />
      ) : null}
      <div className={styles.detailBody}>
        {truncated ? <div className={styles.sectionLabel}>Diff（前 256 KB）</div> : null}
        {loading && diff === null ? (
          <div className={chrome.paneEmpty}>正在加载文件 Diff…</div>
        ) : error && diff === null ? (
          <div className={chrome.paneEmpty}>
            <span>{error}</span>
            {props.onRetry ? (
              <Button size="xs" onClick={props.onRetry}>
                重试
              </Button>
            ) : null}
          </div>
        ) : diff === null ? (
          <div className={chrome.paneEmpty}>未找到该文件的文本差异</div>
        ) : diff ? (
          <DiffLines
            diff={diff}
            filePath={filePath}
            selectable
            selectedRange={
              selection
                ? {
                    filePath: selection.rawPath,
                    startLine: selection.range.startLine,
                    endLine: selection.range.endLine,
                  }
                : null
            }
            onLineClick={handleLineClick}
            onOpenFile={handleOpenFile}
          />
        ) : (
          <div className={chrome.paneEmpty}>无文本差异</div>
        )}
      </div>
      <ReviewBatchDock sessionId={sessionId} />
    </div>
  );
});
