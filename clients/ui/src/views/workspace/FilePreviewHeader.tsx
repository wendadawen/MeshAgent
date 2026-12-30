// 文件预览顶栏（极简单行）：顶栏仅留路径、搜索与 `···` 入口，视图切换与阅读操作全部收敛进 `···` 菜单。

import {
  memo,
  useCallback,
  useEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import type { ReactNode } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { canOpenWorkspaceEditor, openWorkspaceEditor } from "../../state/connection";
import { isOnThisMachine } from "../../state/localHub";
import { useMesh } from "../../state/store";
import { copyText } from "../../state/ui";
import type { OutlineSymbol } from "../../lib/codeOutline";
import { useDismiss, useNarrow } from "../hooks";
import { CodeOutlinePopover } from "./CodeOutlinePopover";
import type { ReviewSessionContext } from "./fileReviewHelpers";
import { gitStatusLabel } from "./filesTreeHelpers";
import { PathBreadcrumbs } from "./PathBreadcrumbs";
import diffStyles from "./FileDiffView.module.css";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

export const FilePreviewHeader = memo(function FilePreviewHeader(props: {
  sessionId: string;
  active?: boolean;
  filePath: string;
  binary: boolean;
  truncated: boolean;
  isExternal: boolean;
  deleted?: boolean;
  gitStatus?: string;
  canDiff: boolean;
  hasRichPreview: boolean;
  isJson: boolean;
  canPrettyJson?: boolean;
  prettyJson: boolean;
  viewMode: "preview" | "source" | "diff";
  searchOpen: boolean;
  isFullscreen: boolean;
  canStepBack?: boolean;
  backTitle?: string;
  showSplitBack?: boolean;
  embeddedInSplit?: boolean;
  treePinned?: boolean;
  onToggleTree?: () => void;
  canSplitDiff?: boolean;
  diffLayout?: "unified" | "split";
  onToggleDiffLayout?: () => void;
  outlineSymbols?: readonly OutlineSymbol[];
  onSelectOutline?: (line: number) => void;
  targetLine?: number;
  highlightEndLine?: number;
  displayedSource: string;
  review?: ReviewSessionContext;
  onStepReview?: (delta: -1 | 1) => void;
  onBack: () => void;
  onExitFullscreen: () => void;
  onEnterFullscreen: () => void;
  onSelectDir?: (dirPath: string) => void;
  onSetViewMode: (mode: "preview" | "source" | "diff") => void;
  onTogglePrettyJson: () => void;
  onToggleSearch: () => void;
  onRefresh: () => void;
  onDownload: () => void;
  inlineTabs?: ReactNode;
}) {
  const { active = true } = props;
  const narrow = useNarrow();
  const [moreOpen, setMoreOpen] = useState(false);
  const [outlineOpen, setOutlineOpen] = useState(false);
  const moreRef = useRef<HTMLDivElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const restoreMoreFocusRef = useRef(false);
  const closeMore = useCallback((restoreFocus = false) => {
    restoreMoreFocusRef.current = restoreFocus;
    setMoreOpen(false);
  }, []);
  const closeOutline = useCallback(() => setOutlineOpen(false), []);
  const dismissMore = useCallback(() => closeMore(true), [closeMore]);
  useDismiss(moreRef, moreOpen, dismissMore);

  useEffect(() => {
    if (!moreOpen) return;
    const first = menuRef.current?.querySelector<HTMLElement>('[role^="menuitem"]:not(:disabled)');
    first?.focus({ preventScroll: true });
  }, [moreOpen]);

  const handleMenuKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    const container = menuRef.current;
    if (!container) return;
    const items = Array.from(
      container.querySelectorAll<HTMLElement>('[role^="menuitem"]:not(:disabled)'),
    );
    if (items.length === 0) return;
    const curIdx = items.findIndex((item) => item === document.activeElement);
    let nextIdx: number | null = null;
    if (e.key === "ArrowDown") nextIdx = curIdx < 0 ? 0 : (curIdx + 1) % items.length;
    else if (e.key === "ArrowUp")
      nextIdx = curIdx < 0 ? items.length - 1 : (curIdx - 1 + items.length) % items.length;
    else if (e.key === "Home") nextIdx = 0;
    else if (e.key === "End") nextIdx = items.length - 1;
    if (nextIdx === null) return;
    e.preventDefault();
    items[nextIdx]?.focus({ preventScroll: true });
  };

  const showOutline = Boolean(
    !props.deleted &&
    !props.binary &&
    props.viewMode === "source" &&
    props.outlineSymbols &&
    props.outlineSymbols.length > 0 &&
    props.onSelectOutline,
  );
  const effectiveOutlineOpen = showOutline && outlineOpen;

  useEffect(() => {
    if (!active && moreOpen) closeMore(false);
    if ((!active || !showOutline) && outlineOpen) setOutlineOpen(false);
  }, [active, moreOpen, closeMore, showOutline, outlineOpen]);

  useEffect(() => {
    setOutlineOpen(false);
  }, [props.filePath]);

  useEffect(() => {
    if (moreOpen || !restoreMoreFocusRef.current) return;
    restoreMoreFocusRef.current = false;
    moreRef.current?.querySelector<HTMLButtonElement>("button")?.focus({ preventScroll: true });
  }, [moreOpen]);

  const session = useMesh((s) => s.sessions.find((item) => item.id === props.sessionId));
  const sessionCwd = session?.cwd ?? null;
  const hub = useMesh((s) => s.hubs.find((item) => item.hubId === s.hubId));
  const canOpenEditor = Boolean(
    !props.deleted &&
    (props.isExternal || sessionCwd) &&
    canOpenWorkspaceEditor() &&
    isOnThisMachine(hub),
  );
  const review = props.review;
  const showReviewNav = Boolean(review && review.files.length >= 2 && props.onStepReview);
  const showSplit = Boolean(
    props.viewMode === "diff" && props.canSplitDiff && props.onToggleDiffLayout,
  );
  const showTreeToggle = Boolean(
    !props.isFullscreen && props.embeddedInSplit && props.onToggleTree,
  );

  const resolvedBackTitle = props.isFullscreen
    ? "退出全屏"
    : props.canStepBack
      ? "返回上一文件"
      : (props.backTitle ?? "返回文件树");

  return (
    <div className={styles.previewHead}>
      {!showTreeToggle || props.showSplitBack ? (
        <IconButton
          size="row"
          title={resolvedBackTitle}
          onClick={props.isFullscreen ? props.onExitFullscreen : props.onBack}
        >
          <Icon name={props.isFullscreen ? "x" : "back"} size={14} />
        </IconButton>
      ) : null}
      {showTreeToggle ? (
        <IconButton
          size="row"
          title={props.treePinned ? "收起目录树" : "展开目录树"}
          aria-label={props.treePinned ? "收起目录树" : "展开目录树"}
          aria-pressed={Boolean(props.treePinned)}
          active={Boolean(props.treePinned)}
          onClick={props.onToggleTree}
        >
          <Icon name="sidebar" size={14} />
        </IconButton>
      ) : null}
      {props.inlineTabs && !props.isFullscreen ? (
        <>
          {props.inlineTabs}
          {props.isExternal ? <span className={styles.extChip}>外部</span> : null}
          {props.deleted ? <span className={diffStyles.deletedChip}>已删除</span> : null}
          {props.gitStatus && !props.isExternal && !props.deleted ? (
            <span
              className={styles.gitChip}
              data-git={props.gitStatus}
              title={gitStatusLabel(props.gitStatus)}
              aria-label={gitStatusLabel(props.gitStatus)}
            >
              {props.gitStatus}
            </span>
          ) : null}
          <PathBreadcrumbs
            path={props.filePath}
            alignEnd
            dirOnly
            className={styles.inlinePath}
            onSelectDir={props.isExternal ? undefined : props.onSelectDir}
          />
        </>
      ) : (
        <>
          {props.isExternal ? <span className={styles.extChip}>外部</span> : null}
          {props.deleted ? <span className={diffStyles.deletedChip}>已删除</span> : null}
          <PathBreadcrumbs
            path={props.filePath}
            alignEnd
            onSelectDir={props.isExternal ? undefined : props.onSelectDir}
          />
          {props.gitStatus && !props.isExternal && !props.deleted ? (
            <span
              className={styles.gitChip}
              data-git={props.gitStatus}
              title={gitStatusLabel(props.gitStatus)}
              aria-label={gitStatusLabel(props.gitStatus)}
            >
              {props.gitStatus}
            </span>
          ) : null}
        </>
      )}
      {props.truncated ? <span className={chrome.miniChip}>已截断</span> : null}
      <div className={styles.previewActions}>
        {showReviewNav && review && props.onStepReview ? (
          <span className={diffStyles.reviewNav} data-review-bar>
            <IconButton
              size="sm"
              disabled={review.index <= 0}
              title="上一个变更文件"
              aria-label="上一个变更文件"
              onClick={() => props.onStepReview?.(-1)}
            >
              <Icon name="chevR" size={12} className={diffStyles.reviewPrev} />
            </IconButton>
            <span className={diffStyles.reviewStepCount}>
              {review.index + 1} / {review.files.length}
            </span>
            <IconButton
              size="sm"
              disabled={review.index >= review.files.length - 1}
              title="下一个变更文件"
              aria-label="下一个变更文件"
              onClick={() => props.onStepReview?.(1)}
            >
              <Icon name="chevR" size={12} />
            </IconButton>
          </span>
        ) : null}
        {!props.binary && (!props.deleted || props.viewMode === "diff") ? (
          <IconButton
            size="row"
            title={props.viewMode === "diff" ? "在 Diff 内查找" : "文件内搜索"}
            active={props.searchOpen}
            onClick={props.onToggleSearch}
          >
            <Icon name="search" size={14} />
          </IconButton>
        ) : null}
        {!props.isFullscreen && narrow ? (
          <IconButton size="row" title="全屏阅读" onClick={props.onEnterFullscreen}>
            <Icon name="maximize" size={14} />
          </IconButton>
        ) : null}
        <div className={styles.moreAnchor} ref={moreRef}>
          <IconButton
            size="row"
            title="更多操作"
            aria-label="更多操作"
            aria-haspopup="menu"
            aria-expanded={moreOpen}
            active={moreOpen || effectiveOutlineOpen}
            onClick={() => {
              setOutlineOpen(false);
              setMoreOpen((v) => !v);
            }}
          >
            <Icon name="more" size={14} />
          </IconButton>
          {moreOpen ? (
            <Popover
              placement="below-end"
              mobileSheet
              sheetTitle="文件操作"
              onDismiss={dismissMore}
            >
              <div ref={menuRef} role="menu" aria-label="文件操作" onKeyDown={handleMenuKeyDown}>
                {props.canDiff && props.viewMode !== "diff" ? (
                  <MenuItem
                    icon="branch"
                    label="查看 Diff"
                    onClick={() => {
                      closeMore(false);
                      props.onSetViewMode("diff");
                    }}
                  />
                ) : null}
                {!props.deleted && props.hasRichPreview && props.viewMode !== "preview" ? (
                  <MenuItem
                    icon="eye"
                    label="预览"
                    onClick={() => {
                      closeMore(false);
                      props.onSetViewMode("preview");
                    }}
                  />
                ) : null}
                {!props.deleted &&
                (props.canDiff || props.hasRichPreview) &&
                props.viewMode !== "source" ? (
                  <MenuItem
                    icon="file"
                    label="源码"
                    onClick={() => {
                      closeMore(false);
                      props.onSetViewMode("source");
                    }}
                  />
                ) : null}
                {!props.deleted && props.isJson && props.viewMode !== "diff" ? (
                  <MenuItem
                    icon="file"
                    label={props.prettyJson ? "原文" : "格式化"}
                    disabled={!props.prettyJson && props.canPrettyJson === false}
                    onClick={() => {
                      closeMore(true);
                      props.onTogglePrettyJson();
                    }}
                  />
                ) : null}
                {showSplit ? (
                  <MenuItem
                    icon="split"
                    label={props.diffLayout === "split" ? "单栏视图" : "左右对照"}
                    onClick={() => {
                      closeMore(true);
                      props.onToggleDiffLayout?.();
                    }}
                  />
                ) : null}
                {showOutline ? (
                  <MenuItem
                    icon="outline"
                    label="符号大纲"
                    onClick={() => {
                      moreRef.current
                        ?.querySelector<HTMLButtonElement>("button")
                        ?.focus({ preventScroll: true });
                      closeMore(false);
                      setOutlineOpen(true);
                    }}
                  />
                ) : null}
                {!props.isFullscreen && !narrow ? (
                  <MenuItem
                    icon="maximize"
                    label="全屏阅读"
                    onClick={() => {
                      moreRef.current
                        ?.querySelector<HTMLButtonElement>("button")
                        ?.focus({ preventScroll: true });
                      closeMore(false);
                      props.onEnterFullscreen();
                    }}
                  />
                ) : null}
                {canOpenEditor ? (
                  <MenuItem
                    icon="compose"
                    label="在 VS Code 中打开"
                    onClick={() => {
                      closeMore(true);
                      void openWorkspaceEditor(props.sessionId, props.filePath, props.targetLine);
                    }}
                  />
                ) : null}
                <MenuItem
                  icon="refresh"
                  label="刷新"
                  onClick={() => {
                    closeMore(true);
                    props.onRefresh();
                  }}
                />
                <MenuItem
                  icon="copy"
                  label="复制路径"
                  onClick={() => {
                    closeMore(true);
                    copyText(props.filePath, "已复制相对路径");
                  }}
                />
                {!props.deleted ? (
                  <MenuItem
                    icon="download"
                    label="下载原文件"
                    onClick={() => {
                      closeMore(true);
                      props.onDownload();
                    }}
                  />
                ) : null}
                {!props.deleted && !props.binary ? (
                  <MenuItem
                    icon="copy"
                    label="复制全文"
                    onClick={() => {
                      closeMore(true);
                      copyText(props.displayedSource, "已复制文件内容");
                    }}
                  />
                ) : null}
              </div>
            </Popover>
          ) : null}
          {showOutline && props.outlineSymbols && props.onSelectOutline ? (
            <CodeOutlinePopover
              symbols={props.outlineSymbols}
              activeLine={props.targetLine}
              open={effectiveOutlineOpen}
              onClose={closeOutline}
              onSelect={props.onSelectOutline}
              anchorRef={moreRef}
            />
          ) : null}
        </div>
      </div>
    </div>
  );
});
