// Git 单文件提交差异视图与未提交差异视图：共享单行顶栏、`···` 菜单与虚拟化 DiffLines 主体。

import { memo, useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { useMinWidth } from "../../components/asyncHooks";
import { DiffLines } from "../../components/DiffLines";
import { splitSourceLines } from "../../components/diffContext";
import { Icon } from "../../components/Icon";
import { Button, IconButton, InlineStepper, Tag } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { usePrefs } from "../../state/prefs";
import { copyText, openWorkspaceDir, openWorkspaceFile } from "../../state/ui";
import { readWorkspaceFile } from "../../state/workspace";
import { useDismiss } from "../hooks";
import { isSafeRepoRelativePath, repoPathToWorkspacePath } from "./fileReviewHelpers";
import { PathBreadcrumbs } from "./PathBreadcrumbs";
import styles from "./GitCommitDetail.module.css";
import chrome from "./workspaceChrome.module.css";

const SPLIT_MIN_WIDTH = 620;

function GitDiffMoreMenu(props: {
  layout: "unified" | "split";
  canSplit: boolean;
  filePath?: string | null;
  commitSha?: string;
  onToggleLayout: () => void;
  onOpenFile?: () => void;
  onCopyPath?: () => void;
}) {
  const [open, setOpen] = useState(false);
  const anchorRef = useRef<HTMLDivElement | null>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss(anchorRef, open, close);
  if (
    !props.canSplit &&
    !props.commitSha &&
    !(props.filePath && (props.onOpenFile || props.onCopyPath))
  ) {
    return null;
  }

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
            {props.commitSha ? (
              <MenuItem
                icon="copy"
                label={`复制 SHA (${props.commitSha.slice(0, 8)})`}
                onClick={() => {
                  close();
                  copyText(props.commitSha!, "已复制 SHA");
                }}
              />
            ) : null}
          </div>
        </Popover>
      ) : null}
    </div>
  );
}

interface GitDiffPaneBaseProps {
  sessionId: string;
  headerPath: string;
  filePath: string | null;
  repoPrefix?: string;
  commitSha?: string;
  headerTag?: ReactNode;
  allowDirSelect: boolean;
  diffKey: string;
  resetSearchKey: string;
  diff: string | null;
  truncated: boolean;
  truncatedLabel: string;
  loading: boolean;
  loadingLabel: string;
  error: string | null;
  nullDiffLabel?: string;
  collapsibleFiles: boolean;
  autoExpandAll?: boolean;
  loadSourceLines?: () => Promise<string[] | null>;
  fileIndex?: number;
  fileCount?: number;
  embeddedInSplit?: boolean;
  sidebarOpen?: boolean;
  onToggleSidebar?: () => void;
  onStepFile?: (delta: -1 | 1) => void;
  onRetry?: () => void;
  onClose: () => void;
}

function GitDiffPaneBase(props: GitDiffPaneBaseProps) {
  const {
    sessionId,
    headerPath,
    filePath,
    repoPrefix,
    commitSha,
    headerTag,
    allowDirSelect,
    diffKey,
    resetSearchKey,
    diff,
    truncated,
    truncatedLabel,
    loading,
    loadingLabel,
    error,
    nullDiffLabel,
    collapsibleFiles,
    autoExpandAll,
    loadSourceLines,
    fileIndex,
    fileCount,
    embeddedInSplit,
    sidebarOpen,
    onToggleSidebar,
    onStepFile,
    onRetry,
    onClose,
  } = props;

  const bodyRef = useRef<HTMLDivElement | null>(null);
  const diffLayout = usePrefs((s) => s.diffLayout);
  const setPrefs = usePrefs((s) => s.set);
  const canSplit = useMinWidth(bodyRef, SPLIT_MIN_WIDTH);
  const layout = canSplit ? diffLayout : "unified";
  const onToggleLayout = useCallback(() => {
    setPrefs({ diffLayout: layout === "split" ? "unified" : "split" });
  }, [layout, setPrefs]);

  const [searchOpen, setSearchOpen] = useState(false);
  const [searchFocusTick, setSearchFocusTick] = useState(0);
  useEffect(() => {
    setSearchOpen(false);
  }, [resetSearchKey]);
  const toggleSearch = useCallback(() => {
    setSearchOpen((prev) => {
      if (!prev) setSearchFocusTick((t) => t + 1);
      return !prev;
    });
  }, []);
  const handleOpenFile = useCallback(
    (targetPath: string) => {
      if (!isSafeRepoRelativePath(targetPath)) return;
      openWorkspaceFile(sessionId, repoPathToWorkspacePath(targetPath, repoPrefix));
    },
    [sessionId, repoPrefix],
  );
  const showStepper =
    onStepFile !== undefined &&
    fileIndex !== undefined &&
    fileCount !== undefined &&
    fileCount >= 2;

  return (
    <div
      className={chrome.root}
      data-diff-search-scope=""
      data-pane-detail={embeddedInSplit ? undefined : ""}
    >
      <div className={chrome.detailHead} data-detail-head="">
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
          <IconButton title="返回" onClick={onClose}>
            <Icon name="back" size={15} />
          </IconButton>
        )}
        <PathBreadcrumbs
          path={headerPath}
          alignEnd
          onSelectDir={allowDirSelect ? (dir) => openWorkspaceDir(sessionId, dir) : undefined}
        />
        {headerTag}
        {showStepper ? (
          <InlineStepper
            index={fileIndex}
            count={fileCount}
            groupLabel="切换变更文件"
            prevLabel="上一个变更文件"
            nextLabel="下一个变更文件"
            onStep={onStepFile}
          />
        ) : null}
        {diff ? (
          <IconButton size="row" title="在 Diff 内查找" active={searchOpen} onClick={toggleSearch}>
            <Icon name="search" size={14} />
          </IconButton>
        ) : null}
        <GitDiffMoreMenu
          layout={layout}
          canSplit={canSplit}
          filePath={filePath}
          commitSha={commitSha}
          onToggleLayout={onToggleLayout}
          onOpenFile={filePath ? () => handleOpenFile(filePath) : undefined}
          onCopyPath={
            filePath
              ? () => copyText(repoPathToWorkspacePath(filePath, repoPrefix), "已复制相对路径")
              : undefined
          }
        />
      </div>
      <div ref={bodyRef} className={styles.detailBody}>
        {truncated ? (
          <div className={`${styles.sectionLabel} ${styles.detailTruncated}`}>{truncatedLabel}</div>
        ) : null}
        {loading && !diff ? (
          <div className={chrome.paneEmpty}>{loadingLabel}</div>
        ) : error && !diff ? (
          <div className={chrome.paneEmpty}>
            <span>{error}</span>
            {onRetry ? (
              <Button size="xs" onClick={onRetry}>
                重试
              </Button>
            ) : null}
          </div>
        ) : diff === null ? (
          <div className={chrome.paneEmpty}>{nullDiffLabel ?? "无文本差异"}</div>
        ) : diff ? (
          <DiffLines
            key={diffKey}
            diff={diff}
            variant="pane"
            filePath={filePath ?? ""}
            collapsibleFiles={collapsibleFiles}
            layout={layout}
            autoExpandAll={autoExpandAll}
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
}

export const GitDirtyDiffPane = memo(function GitDirtyDiffPane(props: {
  sessionId: string;
  title: string;
  path: string | null;
  staged?: boolean;
  repoPrefix?: string;
  diff: string;
  truncated: boolean;
  loading?: boolean;
  error?: string | null;
  fileIndex?: number;
  fileCount?: number;
  embeddedInSplit?: boolean;
  sidebarOpen?: boolean;
  onToggleSidebar?: () => void;
  onStepFile?: (delta: -1 | 1) => void;
  onRetry?: () => void;
  onClose: () => void;
}) {
  const { sessionId, path, staged, repoPrefix } = props;
  const loadSourceLines = useCallback(async (): Promise<string[] | null> => {
    if (!path || staged || !isSafeRepoRelativePath(path)) return null;
    try {
      const file = await readWorkspaceFile(sessionId, repoPathToWorkspacePath(path, repoPrefix));
      if (file.binary || file.truncated) return null;
      return splitSourceLines(file.content);
    } catch {
      return null;
    }
  }, [sessionId, path, staged, repoPrefix]);

  return (
    <GitDiffPaneBase
      sessionId={sessionId}
      headerPath={props.title}
      filePath={path}
      repoPrefix={repoPrefix}
      headerTag={staged ? <Tag accent>已暂存</Tag> : undefined}
      allowDirSelect={Boolean(path && props.title === path && !repoPrefix)}
      diffKey={`${props.title}\0${path ?? ""}\0${staged ? "1" : "0"}`}
      resetSearchKey={`${path ?? ""}\0${staged ? "1" : "0"}`}
      diff={props.diff}
      truncated={props.truncated}
      truncatedLabel="前 256 KB"
      loading={Boolean(props.loading)}
      loadingLabel="正在加载 Diff…"
      error={props.error ?? null}
      collapsibleFiles={path === null}
      autoExpandAll={Boolean(path && !staged)}
      loadSourceLines={path && !staged ? loadSourceLines : undefined}
      fileIndex={props.fileIndex}
      fileCount={props.fileCount}
      embeddedInSplit={props.embeddedInSplit}
      sidebarOpen={props.sidebarOpen}
      onToggleSidebar={props.onToggleSidebar}
      onStepFile={props.onStepFile}
      onRetry={props.onRetry}
      onClose={props.onClose}
    />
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
  return (
    <GitDiffPaneBase
      sessionId={props.sessionId}
      headerPath={props.filePath}
      filePath={props.filePath}
      repoPrefix={props.repoPrefix}
      commitSha={props.sha}
      allowDirSelect={!props.repoPrefix}
      diffKey={`${props.sha}\0${props.filePath}`}
      resetSearchKey={`${props.sha}\0${props.filePath}`}
      diff={props.diff}
      truncated={props.truncated}
      truncatedLabel="Diff（前 256 KB）"
      loading={props.loading}
      loadingLabel="正在加载文件 Diff…"
      error={props.error}
      nullDiffLabel="未找到该文件的文本差异"
      collapsibleFiles={false}
      fileIndex={props.fileIndex}
      fileCount={props.fileCount}
      embeddedInSplit={props.embeddedInSplit}
      sidebarOpen={props.sidebarOpen}
      onToggleSidebar={props.onToggleSidebar}
      onStepFile={props.onStepFile}
      onRetry={props.onRetry}
      onClose={props.onClose}
    />
  );
});
