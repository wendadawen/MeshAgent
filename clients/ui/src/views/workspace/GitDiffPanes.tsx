// Git 单文件提交差异视图与未提交差异视图：极简单行顶栏，次级操作统一收敛进 `···` 菜单。

import { memo, useCallback, useEffect, useRef, useState, type RefObject } from "react";
import { useElementWidth } from "../../components/asyncHooks";
import { DiffLines } from "../../components/DiffLines";
import { splitSourceLines } from "../../components/diffContext";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { resolveCodeWrap, usePrefs } from "../../state/prefs";
import { copyText, openWorkspaceDir, openWorkspaceFile } from "../../state/ui";
import { readWorkspaceFile } from "../../state/workspace";
import { useDismiss, useNarrow } from "../hooks";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { PathBreadcrumbs } from "./PathBreadcrumbs";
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

function GitDiffMoreMenu(props: {
  wordWrap: boolean;
  layout: "unified" | "split";
  canSplit: boolean;
  filePath?: string | null;
  onToggleWrap: () => void;
  onToggleLayout: () => void;
  onOpenFile?: () => void;
  onCopyPath?: () => void;
}) {
  const [open, setOpen] = useState(false);
  const anchorRef = useRef<HTMLDivElement | null>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss(anchorRef, open, close);

  return (
    <div className={styles.moreAnchor} ref={anchorRef}>
      <IconButton
        size="row"
        title="更多操作"
        aria-label="更多操作"
        aria-haspopup="menu"
        aria-expanded={open}
        active={open}
        onClick={() => setOpen((v) => !v)}
      >
        <Icon name="more" size={14} />
      </IconButton>
      {open ? (
        <Popover placement="below-end" mobileSheet sheetTitle="差异操作" onDismiss={close}>
          <div role="menu" aria-label="差异操作">
            <MenuItem
              icon="wrap"
              label={props.wordWrap ? "关闭自动换行" : "自动换行"}
              onClick={() => {
                close();
                props.onToggleWrap();
              }}
            />
            {props.canSplit ? (
              <MenuItem
                icon="split"
                label={props.layout === "split" ? "单栏视图" : "左右对照"}
                onClick={() => {
                  close();
                  props.onToggleLayout();
                }}
              />
            ) : null}
            {props.filePath && props.onOpenFile ? (
              <MenuItem
                icon="external"
                label="打开文件"
                onClick={() => {
                  close();
                  props.onOpenFile?.();
                }}
              />
            ) : null}
            {props.filePath && props.onCopyPath ? (
              <MenuItem
                icon="copy"
                label="复制路径"
                onClick={() => {
                  close();
                  props.onCopyPath?.();
                }}
              />
            ) : null}
          </div>
        </Popover>
      ) : null}
    </div>
  );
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
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchFocusTick, setSearchFocusTick] = useState(0);
  useEffect(() => {
    setSearchOpen(false);
  }, [path, staged]);
  const toggleSearch = useCallback(() => {
    setSearchOpen((prev) => {
      if (!prev) setSearchFocusTick((t) => t + 1);
      return !prev;
    });
  }, []);
  const loadSourceLines = useCallback(async (): Promise<string[] | null> => {
    if (!path) return null;
    try {
      const file = await readWorkspaceFile(sessionId, repoPathToWorkspacePath(path, repoPrefix));
      if (file.binary || file.truncated) return null;
      return splitSourceLines(file.content);
    } catch {
      return null;
    }
  }, [sessionId, path, repoPrefix]);
  const handleOpenFile = useCallback(
    (targetPath: string) =>
      openWorkspaceFile(sessionId, repoPathToWorkspacePath(targetPath, repoPrefix)),
    [sessionId, repoPrefix],
  );
  const showStepper =
    onStepFile !== undefined &&
    fileIndex !== undefined &&
    fileCount !== undefined &&
    fileCount >= 2;

  return (
    <div className={chrome.root} data-diff-search-scope="">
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
        {diff ? (
          <IconButton size="row" title="在 Diff 内查找" active={searchOpen} onClick={toggleSearch}>
            <Icon name="search" size={14} />
          </IconButton>
        ) : null}
        <GitDiffMoreMenu
          wordWrap={diffView.wordWrap}
          layout={diffView.layout}
          canSplit={diffView.canSplit}
          filePath={path}
          onToggleWrap={diffView.onToggleWrap}
          onToggleLayout={diffView.onToggleLayout}
          onOpenFile={path ? () => handleOpenFile(path) : undefined}
          onCopyPath={
            path
              ? () => copyText(repoPathToWorkspacePath(path, repoPrefix), "已复制相对路径")
              : undefined
          }
        />
      </div>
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
            wordWrap={diffView.wordWrap}
            layout={diffView.layout}
            loadSourceLines={path ? loadSourceLines : undefined}
            searchOpen={searchOpen}
            onSearchOpenChange={setSearchOpen}
            searchFocusTick={searchFocusTick}
            onOpenFile={handleOpenFile}
          />
        ) : (
          <div className={chrome.paneEmpty}>无文本差异</div>
        )}
      </div>
    </div>
  );
});

/** 单个提交文件的差异详情页：按需加载单文件 Diff，极简顶栏与 `···` 收敛菜单。 */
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
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchFocusTick, setSearchFocusTick] = useState(0);
  useEffect(() => {
    setSearchOpen(false);
  }, [sha, filePath]);
  const toggleSearch = useCallback(() => {
    setSearchOpen((prev) => {
      if (!prev) setSearchFocusTick((t) => t + 1);
      return !prev;
    });
  }, []);
  const loadSourceLines = useCallback(async (): Promise<string[] | null> => {
    try {
      const file = await readWorkspaceFile(
        sessionId,
        repoPathToWorkspacePath(filePath, repoPrefix),
      );
      if (file.binary || file.truncated) return null;
      return splitSourceLines(file.content);
    } catch {
      return null;
    }
  }, [sessionId, filePath, repoPrefix]);
  const handleOpenFile = useCallback(
    (targetPath: string) =>
      openWorkspaceFile(sessionId, repoPathToWorkspacePath(targetPath, repoPrefix)),
    [sessionId, repoPrefix],
  );
  const showStepper =
    onStepFile !== undefined &&
    fileIndex !== undefined &&
    fileCount !== undefined &&
    fileCount >= 2;

  return (
    <div className={chrome.root} data-diff-search-scope="">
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
        {diff ? (
          <IconButton size="row" title="在 Diff 内查找" active={searchOpen} onClick={toggleSearch}>
            <Icon name="search" size={14} />
          </IconButton>
        ) : null}
        <GitDiffMoreMenu
          wordWrap={diffView.wordWrap}
          layout={diffView.layout}
          canSplit={diffView.canSplit}
          filePath={filePath}
          onToggleWrap={diffView.onToggleWrap}
          onToggleLayout={diffView.onToggleLayout}
          onOpenFile={() => handleOpenFile(filePath)}
          onCopyPath={() =>
            copyText(repoPathToWorkspacePath(filePath, repoPrefix), "已复制相对路径")
          }
        />
      </div>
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
            wordWrap={diffView.wordWrap}
            layout={diffView.layout}
            loadSourceLines={loadSourceLines}
            searchOpen={searchOpen}
            onSearchOpenChange={setSearchOpen}
            searchFocusTick={searchFocusTick}
            onOpenFile={handleOpenFile}
          />
        ) : (
          <div className={chrome.paneEmpty}>无文本差异</div>
        )}
      </div>
    </div>
  );
});
