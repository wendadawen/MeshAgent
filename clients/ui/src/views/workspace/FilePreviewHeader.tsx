// 文件预览顶栏（从 FilePreview.tsx 拆出保持单文件精简）：克制单栏排版，核心切换留在顶栏，低频操作统一收进更多菜单。

import {
  memo,
  useCallback,
  useEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { MenuItem, Popover } from "../../components/overlays";
import { canOpenWorkspaceEditor, openWorkspaceEditor } from "../../state/connection";
import { isOnThisMachine } from "../../state/localHub";
import { toast, useMesh } from "../../state/store";
import { copyText, insertToComposer } from "../../state/ui";
import { formatFileMention } from "../../lib/format";
import type { OutlineSymbol } from "../../lib/codeOutline";
import { useDismiss, useNarrow } from "../hooks";
import { CodeOutlinePopover } from "./CodeOutlinePopover";
import type { ReviewSessionContext } from "./fileReviewHelpers";
import { gitStatusLabel } from "./filesTreeHelpers";
import { PathBreadcrumbs } from "./PathBreadcrumbs";
import readerStyles from "./CodeReader.module.css";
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
  embeddedInSplit?: boolean;
  treePinned?: boolean;
  onToggleTree?: () => void;
  wordWrap?: boolean;
  onToggleWrap?: () => void;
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
  onExitFullscreenForComposer?: () => void;
  onEnterFullscreen: () => void;
  onSelectDir?: (dirPath: string) => void;
  onSetViewMode: (mode: "preview" | "source" | "diff") => void;
  onTogglePrettyJson: () => void;
  onToggleSearch: () => void;
  onRefresh: () => void;
  onDownload: () => void;
}) {
  const { active = true } = props;
  const narrow = useNarrow();
  const [moreOpen, setMoreOpen] = useState(false);
  const [outlineOpen, setOutlineOpen] = useState(false);
  const moreRef = useRef<HTMLDivElement | null>(null);
  const outlineRef = useRef<HTMLDivElement | null>(null);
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

  useEffect(() => {
    if (!active && moreOpen) closeMore(false);
    if ((!active || props.viewMode !== "source") && outlineOpen) setOutlineOpen(false);
  }, [active, moreOpen, closeMore, props.viewMode, outlineOpen]);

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
  const archived = Boolean(session?.archived);
  const hub = useMesh((s) => s.hubs.find((item) => item.hubId === s.hubId));
  const canOpenEditor = Boolean(
    !props.deleted &&
    (props.isExternal || sessionCwd) &&
    canOpenWorkspaceEditor() &&
    isOnThisMachine(hub),
  );
  const review = props.review;
  const showReviewNav = Boolean(review && review.files.length >= 2 && props.onStepReview);

  const showOutlineBtn = Boolean(
    !props.deleted &&
    !props.binary &&
    props.viewMode === "source" &&
    props.outlineSymbols &&
    props.outlineSymbols.length > 0 &&
    props.onSelectOutline,
  );
  const showWrapBtn = Boolean(
    !props.binary &&
    (props.viewMode === "source" || props.viewMode === "diff") &&
    props.onToggleWrap,
  );
  const showTreeToggle = Boolean(
    !props.isFullscreen && props.embeddedInSplit && props.onToggleTree,
  );

  return (
    <div className={styles.previewHead}>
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
      ) : (
        <IconButton
          size="row"
          title={
            props.isFullscreen ? "退出全屏" : props.canStepBack ? "返回上一文件" : "返回文件树"
          }
          onClick={props.isFullscreen ? props.onExitFullscreen : props.onBack}
        >
          <Icon name={props.isFullscreen ? "x" : "back"} size={14} />
        </IconButton>
      )}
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
        {props.canDiff && props.viewMode !== "diff" ? (
          <Button
            size="xs"
            variant="ghost"
            className={styles.previewModeBtn}
            onClick={() => props.onSetViewMode("diff")}
          >
            Diff
          </Button>
        ) : null}
        {!props.deleted && props.hasRichPreview && props.viewMode !== "preview" ? (
          <Button
            size="xs"
            variant="ghost"
            className={styles.previewModeBtn}
            onClick={() => props.onSetViewMode("preview")}
          >
            预览
          </Button>
        ) : null}
        {!props.deleted &&
        (props.canDiff || props.hasRichPreview) &&
        props.viewMode !== "source" ? (
          <Button
            size="xs"
            variant="ghost"
            className={styles.previewModeBtn}
            onClick={() => props.onSetViewMode("source")}
          >
            源码
          </Button>
        ) : null}
        {!props.deleted && props.isJson && props.viewMode !== "diff" ? (
          <Button
            size="xs"
            variant="ghost"
            className={styles.previewModeBtn}
            disabled={!props.prettyJson && props.canPrettyJson === false}
            title={
              !props.prettyJson && props.canPrettyJson === false
                ? "JSON 内容无效或已截断，无法格式化"
                : undefined
            }
            onClick={props.onTogglePrettyJson}
          >
            {props.prettyJson ? "原文" : "格式化"}
          </Button>
        ) : null}
        {showOutlineBtn && props.outlineSymbols && props.onSelectOutline ? (
          <div className={readerStyles.outlineAnchor} ref={outlineRef}>
            <IconButton
              size="row"
              title="符号大纲"
              aria-label="符号大纲"
              aria-haspopup="listbox"
              aria-expanded={outlineOpen}
              active={outlineOpen}
              onClick={() => setOutlineOpen((v) => !v)}
            >
              <Icon name="outline" size={14} />
            </IconButton>
            <CodeOutlinePopover
              symbols={props.outlineSymbols}
              activeLine={props.targetLine}
              open={outlineOpen}
              onClose={closeOutline}
              onSelect={props.onSelectOutline}
              anchorRef={outlineRef}
            />
          </div>
        ) : null}
        {showWrapBtn ? (
          <IconButton
            size="row"
            title={props.wordWrap ? "关闭自动换行" : "自动换行"}
            aria-label="自动换行"
            aria-pressed={Boolean(props.wordWrap)}
            active={Boolean(props.wordWrap)}
            onClick={props.onToggleWrap}
          >
            <Icon name="wrap" size={14} />
          </IconButton>
        ) : null}
        {props.viewMode === "diff" && props.canSplitDiff && props.onToggleDiffLayout ? (
          <IconButton
            size="row"
            title={props.diffLayout === "split" ? "单栏视图" : "左右对照"}
            aria-label={props.diffLayout === "split" ? "单栏视图" : "左右对照"}
            aria-pressed={props.diffLayout === "split"}
            active={props.diffLayout === "split"}
            onClick={props.onToggleDiffLayout}
          >
            <Icon name="split" size={14} />
          </IconButton>
        ) : null}
        {!props.deleted && !props.binary && props.viewMode !== "diff" ? (
          <IconButton
            size="row"
            title="文件内搜索"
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
            active={moreOpen}
            onClick={() => setMoreOpen((v) => !v)}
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
                {!props.isFullscreen && !narrow ? (
                  <MenuItem
                    icon="maximize"
                    label="全屏阅读"
                    onClick={() => {
                      // 先将焦点移回「更多操作」触发按钮，确保 useFocusTrap 记录存活节点并在退出全屏后正确归还焦点。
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
                      void openWorkspaceEditor(props.sessionId, props.filePath);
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
                  icon="inter"
                  label="插入路径到输入框"
                  disabled={archived}
                  onClick={() => {
                    closeMore(false);
                    if (archived) return;
                    (props.onExitFullscreenForComposer ?? props.onExitFullscreen)();
                    insertToComposer(
                      props.sessionId,
                      formatFileMention(props.filePath, props.targetLine, props.highlightEndLine),
                    );
                    toast("已插入路径到输入框", "check");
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
        </div>
      </div>
    </div>
  );
});
