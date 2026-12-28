// Git 单文件提交差异视图与未提交差异视图（从 GitCommitDetail.tsx 拆出保持单文件精简）。

import { memo, useCallback, useEffect, useRef, useState, type RefObject } from "react";
import { useElementWidth } from "../../components/asyncHooks";
import { DiffLines, type DiffLineClickInfo } from "../../components/DiffLines";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import { formatFileMention } from "../../lib/format";
import { resolveCodeWrap, usePrefs } from "../../state/prefs";
import { nextLineSelection, type LineSelection } from "../../state/reviewAnnotations";
import { toast } from "../../state/store";
import { copyText, insertToComposer, openWorkspaceDir, openWorkspaceFile } from "../../state/ui";
import { useNarrow } from "../hooks";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { PathBreadcrumbs } from "./PathBreadcrumbs";
import { ReviewBatchDock, ReviewSelectionBar } from "./ReviewQuoteBar";
import styles from "./GitCommitDetail.module.css";
import chrome from "./workspaceChrome.module.css";

const SPLIT_MIN_WIDTH = 620;

function useGitDiffViewPrefs(containerRef: RefObject<HTMLDivElement | null>) {
  const narrow = useNarrow();
  const codeWrapPref = usePrefs((s) => s.codeWrap);
  const diffLayout = usePrefs((s) => s.diffLayout);
  const setPrefs = usePrefs((s) => s.set);
  const width = useElementWidth(containerRef);

  const wordWrap = resolveCodeWrap(codeWrapPref, narrow);
  const canSplit = width >= SPLIT_MIN_WIDTH;
  const layout = canSplit ? diffLayout : "unified";

  const onToggleWrap = useCallback(() => {
    setPrefs({ codeWrap: !wordWrap });
  }, [setPrefs, wordWrap]);

  const onToggleLayout = useCallback(() => {
    setPrefs({ diffLayout: layout === "split" ? "unified" : "split" });
  }, [layout, setPrefs]);

  return { wordWrap, layout, canSplit, onToggleWrap, onToggleLayout };
}

function DiffFileStepper(props: {
  fileIndex: number;
  fileCount: number;
  onStepFile: (delta: -1 | 1) => void;
}) {
  const { fileIndex, fileCount, onStepFile } = props;
  const atStart = fileIndex <= 0;
  const atEnd = fileIndex >= fileCount - 1;
  return (
    <div className={styles.fileStepper} role="group" aria-label="切换变更文件">
      <button
        type="button"
        className={styles.stepBtn}
        title="上一个变更文件"
        aria-label="上一个变更文件"
        disabled={atStart}
        onClick={() => onStepFile(-1)}
      >
        <Icon name="chevR" size={12} className={styles.stepPrevIcon} />
      </button>
      <span className={styles.stepCount} aria-live="polite">
        {fileIndex + 1} / {fileCount}
      </span>
      <button
        type="button"
        className={styles.stepBtn}
        title="下一个变更文件"
        aria-label="下一个变更文件"
        disabled={atEnd}
        onClick={() => onStepFile(1)}
      >
        <Icon name="chevR" size={12} />
      </button>
    </div>
  );
}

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
  fileIndex?: number;
  fileCount?: number;
  embeddedInSplit?: boolean;
  sidebarOpen?: boolean;
  onToggleSidebar?: () => void;
  onStepFile?: (delta: -1 | 1) => void;
  onClose: () => void;
}) {
  const {
    sessionId,
    path,
    staged,
    repoPrefix,
    diff,
    truncated,
    fileIndex,
    fileCount,
    embeddedInSplit,
    sidebarOpen,
    onToggleSidebar,
    onStepFile,
  } = props;
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const diffView = useGitDiffViewPrefs(bodyRef);
  const { selection, setSelection, handleLineClick, handleOpenFile, handleQuoteFile } =
    useGitDiffSelection(sessionId, repoPrefix, `${path ?? ""}\0${diff}`);
  const showStepper =
    onStepFile !== undefined &&
    fileIndex !== undefined &&
    fileCount !== undefined &&
    fileCount >= 2;

  return (
    <div className={chrome.root}>
      <div className={chrome.paneHeader}>
        {embeddedInSplit ? (
          onToggleSidebar ? (
            <IconButton
              size="row"
              active={sidebarOpen}
              aria-pressed={sidebarOpen}
              title={sidebarOpen ? "收起提交列表" : "展开提交列表"}
              onClick={onToggleSidebar}
            >
              <Icon name="sidebar" size={14} />
            </IconButton>
          ) : null
        ) : (
          <IconButton title="返回" onClick={props.onClose}>
            <Icon name="back" size={14} />
          </IconButton>
        )}
        <PathBreadcrumbs
          path={props.title}
          onSelectDir={
            path && props.title === path && !repoPrefix
              ? (dir) => openWorkspaceDir(sessionId, dir)
              : undefined
          }
        />
        {staged ? <Tag accent>已暂存</Tag> : null}
        {showStepper ? (
          <DiffFileStepper fileIndex={fileIndex} fileCount={fileCount} onStepFile={onStepFile} />
        ) : null}
        <IconButton
          size="row"
          title={diffView.wordWrap ? "关闭自动换行" : "自动换行"}
          aria-label="自动换行"
          aria-pressed={diffView.wordWrap}
          active={diffView.wordWrap}
          onClick={diffView.onToggleWrap}
        >
          <Icon name="wrap" size={14} />
        </IconButton>
        {diffView.canSplit ? (
          <IconButton
            size="row"
            title={diffView.layout === "split" ? "单栏视图" : "左右对照"}
            aria-label={diffView.layout === "split" ? "单栏视图" : "左右对照"}
            aria-pressed={diffView.layout === "split"}
            active={diffView.layout === "split"}
            onClick={diffView.onToggleLayout}
          >
            <Icon name="split" size={14} />
          </IconButton>
        ) : null}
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
      <div ref={bodyRef} className={styles.detailBody}>
        {truncated ? (
          <div className={`${styles.sectionLabel} ${styles.detailTruncated}`}>前 256 KB</div>
        ) : null}
        {diff ? (
          <DiffLines
            diff={diff}
            variant="pane"
            filePath={path ?? ""}
            collapsibleFiles={path === null}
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
            wordWrap={diffView.wordWrap}
            layout={diffView.layout}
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
  fileIndex?: number;
  fileCount?: number;
  embeddedInSplit?: boolean;
  sidebarOpen?: boolean;
  onToggleSidebar?: () => void;
  onStepFile?: (delta: -1 | 1) => void;
  onClose: () => void;
  onRetry?: () => void;
}) {
  const {
    sessionId,
    sha,
    filePath,
    repoPrefix,
    diff,
    truncated,
    loading,
    error,
    fileIndex,
    fileCount,
    embeddedInSplit,
    sidebarOpen,
    onToggleSidebar,
    onStepFile,
  } = props;
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const diffView = useGitDiffViewPrefs(bodyRef);
  const { selection, setSelection, handleLineClick, handleOpenFile, handleQuoteFile } =
    useGitDiffSelection(sessionId, repoPrefix, `${sha}\0${filePath}\0${diff ?? ""}`);
  const showStepper =
    onStepFile !== undefined &&
    fileIndex !== undefined &&
    fileCount !== undefined &&
    fileCount >= 2;

  return (
    <div className={chrome.root}>
      <div className={chrome.paneHeader}>
        {embeddedInSplit ? (
          onToggleSidebar ? (
            <IconButton
              size="row"
              active={sidebarOpen}
              aria-pressed={sidebarOpen}
              title={sidebarOpen ? "收起提交列表" : "展开提交列表"}
              onClick={onToggleSidebar}
            >
              <Icon name="sidebar" size={14} />
            </IconButton>
          ) : null
        ) : (
          <IconButton title="返回" onClick={props.onClose}>
            <Icon name="back" size={14} />
          </IconButton>
        )}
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
        {showStepper ? (
          <DiffFileStepper fileIndex={fileIndex} fileCount={fileCount} onStepFile={onStepFile} />
        ) : null}
        <IconButton
          size="row"
          title={diffView.wordWrap ? "关闭自动换行" : "自动换行"}
          aria-label="自动换行"
          aria-pressed={diffView.wordWrap}
          active={diffView.wordWrap}
          onClick={diffView.onToggleWrap}
        >
          <Icon name="wrap" size={14} />
        </IconButton>
        {diffView.canSplit ? (
          <IconButton
            size="row"
            title={diffView.layout === "split" ? "单栏视图" : "左右对照"}
            aria-label={diffView.layout === "split" ? "单栏视图" : "左右对照"}
            aria-pressed={diffView.layout === "split"}
            active={diffView.layout === "split"}
            onClick={diffView.onToggleLayout}
          >
            <Icon name="split" size={14} />
          </IconButton>
        ) : null}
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
      <div ref={bodyRef} className={styles.detailBody}>
        {truncated ? (
          <div className={`${styles.sectionLabel} ${styles.detailTruncated}`}>
            Diff（前 256 KB）
          </div>
        ) : null}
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
            variant="pane"
            filePath={filePath}
            collapsibleFiles={false}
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
            wordWrap={diffView.wordWrap}
            layout={diffView.layout}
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
