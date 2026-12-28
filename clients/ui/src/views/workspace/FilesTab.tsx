// 工作区「文件」标签页：窄屏单栏目录树/预览，宽屏（≥720px）自动进化为左树右码双栏工作台与多文件标签栏。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { useElementWidth } from "../../components/asyncHooks";
import { IconButton } from "../../components/controls";
import {
  closeAllCodeTabs,
  closeCodeTab,
  closeOtherCodeTabs,
  makeCodeReaderScopeKey,
  openCodeTab,
  setActiveCodeTab,
  useCodeReader,
  type OpenFileTab,
} from "../../state/codeReader";
import { reportError, toError } from "../../state/errors";
import { usePrefs } from "../../state/prefs";
import { toast, useMesh } from "../../state/store";
import type { FileContent, FileEntry, Session } from "../../state/types";
import { clearFileOpenRequest, copyText, insertToComposer } from "../../state/ui";
import { readWorkspaceFile } from "../../state/workspace";
import { useHubSlotGuard } from "../hooks";
import { EditorOpenMenu } from "./EditorOpenMenu";
import { FileContextMenu, type FileContextMenuState } from "./FileContextMenu";
import { FilePreviewPane } from "./filePreview";
import {
  FileSearchResults,
  makeDeletedPreviewFile,
  reviewContextFromRequest,
  type OpenFileOptions,
  type PreviewEntry,
} from "./fileReviewHelpers";
import { formatFileMention } from "../../lib/format";
import { findTreeEntry } from "./filesTreeHelpers";
import { FileTree } from "./FileTree";
import { FilterInput } from "../../components/FilterInput";
import { OpenFileTabs } from "./OpenFileTabs";
import { ReviewBatchDock } from "./ReviewQuoteBar";
import { useFilesTree } from "./useFilesTree";
import styles from "./FilesTab.module.css";
import workbenchStyles from "./OpenFileTabs.module.css";
import chrome from "./workspaceChrome.module.css";

const MAX_HISTORY_CONTENT_CHARS = 256 * 1024;
const SPLIT_WORKBENCH_MIN_WIDTH = 720;
const EMPTY_TABS: readonly OpenFileTab[] = [];

type PreviewHistoryItem = PreviewEntry & { needsReload?: boolean };

function toHistoryItem(entry: PreviewEntry): PreviewHistoryItem {
  const payloadChars = entry.file.content.length + (entry.file.data_base64?.length ?? 0);
  if (payloadChars <= MAX_HISTORY_CONTENT_CHARS) return entry;
  return {
    ...entry,
    file: { ...entry.file, content: "", data_base64: null },
    needsReload: true,
  };
}

/** 外壳按 Hub、会话与工作目录设 key，切换会话或目录变更时由 React 卸载重挂，天然丢弃旧目录树与在途请求。 */
export function FilesTab(props: { session: Session; active?: boolean }) {
  const hubId = useMesh((s) => s.hubId);
  return (
    <FilesPane
      key={`${hubId ?? ""}\0${props.session.id}\0${props.session.cwd ?? ""}`}
      session={props.session}
      hubId={hubId}
      active={props.active ?? true}
    />
  );
}

function FilesPane(props: { session: Session; hubId: string | null; active: boolean }) {
  const { session, hubId, active } = props;
  const rootRef = useRef<HTMLDivElement | null>(null);
  const listScrollRef = useRef<HTMLDivElement | null>(null);
  const connected = useMesh((s) => s.connection.state === "connected");
  const archived = useMesh((s) =>
    Boolean(s.sessions.find((item) => item.id === session.id)?.archived),
  );
  const guard = useHubSlotGuard(hubId);
  const fileOpenRequest = useMesh((s) => s.fileOpenRequest);
  const scopeKey = makeCodeReaderScopeKey(hubId, session.id);
  const readerScope = useCodeReader((s) => s.scopes[scopeKey]);
  const openTabs = readerScope?.tabs ?? EMPTY_TABS;
  const filesTreePinned = usePrefs((s) => s.filesTreePinned);

  const containerWidth = useElementWidth(rootRef);
  const [preview, setPreview] = useState<PreviewEntry | null>(null);
  const [history, setHistory] = useState<PreviewHistoryItem[]>([]);
  const historyRef = useRef<PreviewHistoryItem[]>([]);
  const [loadingFile, setLoadingFile] = useState(false);
  const [ctxMenu, setCtxMenu] = useState<FileContextMenuState | null>(null);
  const previewRef = useRef<PreviewEntry | null>(null);
  previewRef.current = preview;
  const pendingReviewIdxRef = useRef<number | null>(null);
  const autoRestoredRef = useRef<string | null>(null);

  const splitWorkbench = containerWidth >= SPLIT_WORKBENCH_MIN_WIDTH;
  const splitWorkbenchRef = useRef(splitWorkbench);
  splitWorkbenchRef.current = splitWorkbench;
  const showTree = splitWorkbench ? filesTreePinned : !preview;
  const activeTabPath = preview?.file.path ?? readerScope?.activePath ?? null;

  const toggleTreePinned = useCallback(() => {
    usePrefs.getState().set({ filesTreePinned: !usePrefs.getState().filesTreePinned });
  }, []);

  const updateHistory = useCallback((next: PreviewHistoryItem[]) => {
    historyRef.current = next;
    setHistory(next);
  }, []);

  const fs = useFilesTree({ session, connected, active, treeVisible: showTree, guard });

  useEffect(() => {
    if (!active || !showTree) setCtxMenu(null);
  }, [active, showTree]);

  const handleInsertRef = (path: string) => {
    if (archived) return;
    insertToComposer(session.id, formatFileMention(path));
    toast("已插入路径到输入框", "check");
  };

  const openFile = useCallback(
    async (
      rel: string,
      opts?: OpenFileOptions,
    ): Promise<"ok" | "missing" | "failed" | "aborted"> => {
      const alive = guard.begin("file");
      fs.clearFocusDir();
      setLoadingFile(true);
      const samePrev =
        opts?.keepHistory && previewRef.current?.file.path === rel ? previewRef.current : null;
      const applyPreview = (file: FileContent, deleted = false) => {
        const prev = previewRef.current;
        if (opts?.pushHistory && prev && prev.file.path !== file.path) {
          updateHistory([...historyRef.current.slice(-19), toHistoryItem(prev)]);
        } else if (!opts?.pushHistory && !opts?.keepHistory) {
          updateHistory([]);
        }
        const meta = opts?.entry ?? findTreeEntry(fs.treeRef.current, file.path);
        const curSame = opts?.keepHistory && prev?.file.path === file.path ? prev : null;
        const gitStatus = file.git_status ?? meta?.git_status;
        const gitPath = file.git_path ?? meta?.git_path;
        const gitStaged = Boolean(file.git_staged || meta?.git_staged);
        openCodeTab(scopeKey, {
          path: file.path,
          title: file.path.split(/[/\\]/).pop() || file.path,
          gitStatus,
          gitPath,
          gitStaged,
        });
        setPreview({
          file,
          deleted,
          line: opts?.line,
          endLine: opts?.endLine,
          gitStatus,
          gitPath,
          gitStaged,
          gitBaseSha: opts?.gitBaseSha ?? curSame?.gitBaseSha,
          gitHeadSha: opts?.gitHeadSha ?? curSame?.gitHeadSha,
          initialDiff: deleted ? true : (opts?.initialDiff ?? curSame?.initialDiff),
          fallbackDiff: opts?.fallbackDiff ?? curSame?.fallbackDiff,
          review: opts?.review ?? curSame?.review,
          jumpTick: opts?.jumpTick,
        });
      };
      try {
        const file = await readWorkspaceFile(session.id, rel);
        if (!alive()) return "aborted";
        applyPreview(file);
        return "ok";
      } catch (err) {
        if (!alive()) return "aborted";
        const code = toError(err).code;
        const canReviewDeleted = Boolean(
          opts?.initialDiff ||
          opts?.fallbackDiff ||
          opts?.review ||
          samePrev?.deleted ||
          samePrev?.initialDiff ||
          samePrev?.fallbackDiff ||
          samePrev?.review,
        );
        if (canReviewDeleted && code === "path_not_found") {
          applyPreview(makeDeletedPreviewFile(rel), true);
          return "ok";
        }
        reportError(err);
        return code === "path_not_found" ? "missing" : "failed";
      } finally {
        if (alive()) setLoadingFile(false);
      }
    },
    [session.id, scopeKey, guard, fs.clearFocusDir, fs.treeRef, updateHistory],
  );

  const revealDir = useCallback(
    async (dirPath: string) => {
      if (splitWorkbenchRef.current) {
        if (!usePrefs.getState().filesTreePinned) {
          usePrefs.getState().set({ filesTreePinned: true });
        }
      } else {
        guard.invalidate("file");
        setPreview(null);
        updateHistory([]);
        setLoadingFile(false);
      }
      await fs.revealDir(dirPath);
    },
    [guard, fs.revealDir, updateHistory],
  );

  const handleSearchSymbol = useCallback(
    (symbol: string) => {
      const trimmed = symbol.trim();
      if (!trimmed) return;
      if (splitWorkbenchRef.current) {
        if (!usePrefs.getState().filesTreePinned) {
          usePrefs.getState().set({ filesTreePinned: true });
        }
      } else {
        guard.invalidate("file");
        setLoadingFile(false);
        setPreview(null);
      }
      fs.setQuery(trimmed);
    },
    [guard, fs.setQuery],
  );

  const handleSelectTab = useCallback(
    (path: string) => {
      if (previewRef.current?.file.path === path) return;
      setActiveCodeTab(scopeKey, path);
      void openFile(path, { keepHistory: true });
    },
    [scopeKey, openFile],
  );

  const handleCloseTab = useCallback(
    (path: string) => {
      const curPath =
        previewRef.current?.file.path ?? useCodeReader.getState().scopes[scopeKey]?.activePath;
      const wasCurrent = curPath === path;
      closeCodeTab(scopeKey, path);
      if (!wasCurrent) return;
      const nextActive = useCodeReader.getState().scopes[scopeKey]?.activePath ?? null;
      if (nextActive) {
        void openFile(nextActive, { keepHistory: true });
      } else {
        guard.invalidate("file");
        setLoadingFile(false);
        setPreview(null);
      }
    },
    [scopeKey, guard, openFile],
  );

  const handleCloseOtherTabs = useCallback(
    (keepPath: string) => {
      closeOtherCodeTabs(scopeKey, keepPath);
      if (previewRef.current?.file.path !== keepPath) {
        void openFile(keepPath, { keepHistory: true });
      }
    },
    [scopeKey, openFile],
  );

  const handleCloseAllTabs = useCallback(() => {
    closeAllCodeTabs(scopeKey);
    guard.invalidate("file");
    setLoadingFile(false);
    setPreview(null);
  }, [scopeKey, guard]);

  const hasPendingOpenRequest = fileOpenRequest?.sessionId === session.id;
  // 切换会话回切或从其他标签切回时，宽屏工作台按已保存的激活标签自动恢复文件内容，避免只剩激活标签栏与空白编辑器。
  useEffect(() => {
    if (!activeTabPath) {
      autoRestoredRef.current = null;
      return;
    }
    if (!active || !connected || !splitWorkbench || preview || loadingFile || hasPendingOpenRequest)
      return;
    if (autoRestoredRef.current === activeTabPath) return;
    autoRestoredRef.current = activeTabPath;
    void openFile(activeTabPath, { keepHistory: true });
  }, [
    active,
    connected,
    splitWorkbench,
    preview,
    loadingFile,
    hasPendingOpenRequest,
    activeTabPath,
    openFile,
  ]);

  useEffect(() => {
    if (!fileOpenRequest || fileOpenRequest.sessionId !== session.id) return;
    clearFileOpenRequest(fileOpenRequest.tick);
    if (fileOpenRequest.kind === "dir") {
      void revealDir(fileOpenRequest.path);
      return;
    }
    if (fileOpenRequest.kind === "search") {
      handleSearchSymbol(fileOpenRequest.path);
      return;
    }
    void openFile(fileOpenRequest.path, {
      line: fileOpenRequest.line,
      endLine: fileOpenRequest.endLine,
      initialDiff: fileOpenRequest.initialDiff,
      fallbackDiff: fileOpenRequest.fallbackDiff,
      gitBaseSha: fileOpenRequest.gitBaseSha,
      gitHeadSha: fileOpenRequest.gitHeadSha,
      review: reviewContextFromRequest(fileOpenRequest),
      jumpTick: fileOpenRequest.tick,
      pushHistory: true,
    });
  }, [fileOpenRequest, session.id, openFile, revealDir, handleSearchSymbol]);

  useEffect(() => {
    pendingReviewIdxRef.current = preview?.review?.index ?? null;
  }, [preview?.review?.index]);

  const handleStepReview = useCallback(
    (delta: -1 | 1) => {
      const review = previewRef.current?.review;
      if (!review) return;
      const baseIdx = pendingReviewIdxRef.current ?? review.index;
      const nextIdx = baseIdx + delta;
      const nextItem = review.files[nextIdx];
      if (!nextItem) return;
      // 同步推进暂存下标，避免连点「下一个变更文件」重复读取旧 index。
      pendingReviewIdxRef.current = nextIdx;
      void openFile(nextItem.path, {
        initialDiff: true,
        fallbackDiff: nextItem.diff,
        gitBaseSha: review.gitBaseSha,
        gitHeadSha: review.gitHeadSha,
        review: { ...review, index: nextIdx },
        keepHistory: true,
      }).then((status) => {
        if (status !== "ok" && pendingReviewIdxRef.current === nextIdx) {
          pendingReviewIdxRef.current = previewRef.current?.review?.index ?? null;
        }
      });
    },
    [openFile],
  );

  const handlePreviewBack = () => {
    guard.invalidate("file");
    setLoadingFile(false);
    const stack = historyRef.current;
    if (stack.length === 0) {
      setPreview(null);
      return;
    }
    const prev = stack[stack.length - 1] ?? null;
    const nextStack = stack.slice(0, -1);
    updateHistory(nextStack);
    if (!prev) {
      setPreview(null);
      return;
    }
    if (prev.needsReload) {
      void openFile(prev.file.path, {
        line: prev.line,
        endLine: prev.endLine,
        initialDiff: prev.initialDiff,
        fallbackDiff: prev.fallbackDiff,
        gitBaseSha: prev.gitBaseSha,
        gitHeadSha: prev.gitHeadSha,
        review: prev.review,
        jumpTick: prev.jumpTick,
        keepHistory: true,
      }).then((status) => {
        // 已删除大文件（missing）不回压历史栈，避免困住用户；瞬态失败或被中断则回填历史项。
        if (
          (status === "failed" || status === "aborted") &&
          historyRef.current === nextStack &&
          previewRef.current
        ) {
          updateHistory([...nextStack, prev]);
        }
      });
      return;
    }
    setPreview(prev);
  };

  const handleOpenEntry = useCallback(
    (entry: FileEntry) => {
      void openFile(entry.path, { entry });
    },
    [openFile],
  );

  const showTabBar = splitWorkbench
    ? openTabs.length > 0
    : Boolean(preview) && openTabs.length >= 2;
  const editorClass = splitWorkbench ? workbenchStyles.editorArea : workbenchStyles.singleEditor;
  const treeClass = splitWorkbench
    ? `${workbenchStyles.treeSidebar} ${styles.treeRoot}`
    : `${workbenchStyles.singleTree} ${styles.treeRoot}`;

  return (
    <div
      ref={rootRef}
      className={chrome.root}
      data-split-workbench={splitWorkbench ? "true" : undefined}
    >
      <div className={splitWorkbench ? workbenchStyles.workbench : workbenchStyles.singlePane}>
        <div hidden={!showTree} className={treeClass}>
          <div className={`${chrome.paneHeader} ${styles.treeHeader}`}>
            <FilterInput
              grow
              value={fs.query}
              placeholder="搜索文件或内容…"
              clearLabel="清空搜索"
              onChange={fs.setQuery}
            />
            <div className={styles.treeActions}>
              {session.cwd ? (
                <IconButton
                  active={fs.dirtyOnly}
                  aria-pressed={fs.dirtyOnly}
                  title={fs.dirtyOnly ? "显示全部文件" : "仅看 Git 改动"}
                  onClick={fs.toggleDirtyOnly}
                >
                  <Icon name="branch" size={14} />
                </IconButton>
              ) : null}
              <IconButton
                active={fs.showHidden}
                aria-pressed={fs.showHidden}
                title={fs.showHidden ? "隐藏点文件" : "显示隐藏文件"}
                onClick={() => fs.setShowHidden((v) => !v)}
              >
                <Icon name={fs.showHidden ? "eye" : "eyeOff"} size={14} />
              </IconButton>
              {fs.hasExpanded && !fs.matches ? (
                <IconButton title="折叠全部目录" onClick={fs.collapseAllDirs}>
                  <Icon name="collapseAll" size={14} />
                </IconButton>
              ) : null}
              {showTree ? <EditorOpenMenu sessionId={session.id} /> : null}
              <IconButton title="刷新目录" onClick={fs.refreshOpenDirs}>
                <Icon name="refresh" size={14} />
              </IconButton>
            </div>
          </div>

          <div ref={listScrollRef} className={`${chrome.paneList} ${styles.list}`}>
            <div className={styles.treeCard}>
              {!splitWorkbench && loadingFile && !preview ? (
                <div className={chrome.paneEmpty}>正在读取文件…</div>
              ) : null}
              {fs.searching ? (
                <div className={chrome.paneEmpty}>正在搜索…</div>
              ) : fs.matches ? (
                <FileSearchResults
                  matches={fs.matches}
                  tree={fs.tree}
                  onOpen={(path, line, entry) => void openFile(path, { line, entry })}
                />
              ) : (
                <FileTree
                  tree={fs.tree}
                  expanded={fs.expanded}
                  loadingDir={fs.loadingDir}
                  filter={fs.filter}
                  visible={showTree}
                  focusDir={fs.focusDir}
                  scrollRef={listScrollRef}
                  onToggle={fs.toggleDirChain}
                  onOpen={handleOpenEntry}
                  onInsert={handleInsertRef}
                  onContextMenu={(entry, x, y) => setCtxMenu({ entry, x, y })}
                />
              )}
            </div>
          </div>
          {ctxMenu ? (
            <FileContextMenu
              menu={ctxMenu}
              readOnly={archived}
              onClose={() => setCtxMenu(null)}
              onCopyPath={(p) => void copyText(p, "已复制相对路径")}
              onInsertRef={handleInsertRef}
              onViewDiff={(entry) => void openFile(entry.path, { entry, initialDiff: true })}
            />
          ) : null}
          {!preview ? <ReviewBatchDock sessionId={session.id} /> : null}
        </div>

        <div hidden={!splitWorkbench && !preview} className={editorClass}>
          {showTabBar ? (
            <OpenFileTabs
              tabs={openTabs}
              activePath={activeTabPath}
              compact={!splitWorkbench}
              onSelect={handleSelectTab}
              onClose={handleCloseTab}
              onCloseOthers={handleCloseOtherTabs}
              onCloseAll={handleCloseAllTabs}
            />
          ) : null}
          {loadingFile && preview ? (
            <div className={styles.diffNotice} role="status" aria-live="polite">
              正在读取文件…
            </div>
          ) : null}
          {preview ? (
            <FilePreviewPane
              key={`${preview.file.path}:${Boolean(preview.initialDiff)}:${Boolean(preview.deleted)}`}
              sessionId={session.id}
              scopeKey={scopeKey}
              embeddedInSplit={splitWorkbench}
              treePinned={filesTreePinned}
              onToggleTree={splitWorkbench ? toggleTreePinned : undefined}
              onSearchSymbol={handleSearchSymbol}
              file={preview.file}
              deleted={preview.deleted}
              highlightLine={preview.line}
              highlightEndLine={preview.endLine}
              gitStatus={preview.gitStatus}
              gitPath={preview.gitPath}
              gitStaged={preview.gitStaged}
              gitBaseSha={preview.gitBaseSha}
              gitHeadSha={preview.gitHeadSha}
              initialDiff={preview.initialDiff}
              fallbackDiff={preview.fallbackDiff}
              review={preview.review}
              jumpTick={preview.jumpTick}
              canStepBack={history.length > 0}
              active={active}
              onBack={handlePreviewBack}
              onStepReview={preview.review ? handleStepReview : undefined}
              onSelectDir={(dir) => void revealDir(dir)}
              onRefresh={() =>
                void openFile(preview.file.path, {
                  line: preview.line,
                  endLine: preview.endLine,
                  gitBaseSha: preview.gitBaseSha,
                  gitHeadSha: preview.gitHeadSha,
                  initialDiff: preview.deleted ? true : preview.initialDiff,
                  fallbackDiff: preview.fallbackDiff,
                  review: preview.review,
                  keepHistory: true,
                })
              }
            />
          ) : splitWorkbench ? (
            loadingFile ? (
              <div className={chrome.paneEmpty}>正在读取文件…</div>
            ) : (
              <div className={workbenchStyles.emptyEditor}>
                <span className={workbenchStyles.emptyIcon}>
                  <Icon name="file" size={22} />
                </span>
                <p className={workbenchStyles.emptyText}>
                  <span>从左侧选择文件，或按</span>
                  <kbd className={workbenchStyles.kbd}>⌘P</kbd>
                  <span>快速打开文件</span>
                </p>
                {!filesTreePinned ? (
                  <button
                    type="button"
                    className={workbenchStyles.emptyActionBtn}
                    onClick={toggleTreePinned}
                  >
                    <Icon name="sidebar" size={14} />
                    <span>展开目录树</span>
                  </button>
                ) : null}
              </div>
            )
          ) : null}
        </div>
      </div>
    </div>
  );
}
