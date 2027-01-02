// 工作区「文件」标签页：窄屏单栏目录树/预览，宽屏（≥720px）自动进化为可拖宽左树右码双栏工作台与多文件标签栏。

import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { useMinWidth } from "../../components/asyncHooks";
import {
  closeCodeTab,
  makeCodeReaderScopeKey,
  openCodeTab,
  setActiveCodeTab,
  useCodeReader,
  type OpenFileTab,
} from "../../state/codeReader";
import { reportError, toError } from "../../state/errors";
import { SIZE, usePrefs } from "../../state/prefs";
import { toast, useMesh } from "../../state/store";
import type { FileContent, FileEntry, Session } from "../../state/types";
import { clearFileOpenRequest, copyText, insertToComposer } from "../../state/ui";
import { readWorkspaceFile } from "../../state/workspace";
import { useHubSlotGuard, useNarrow, useSplitPaneDrag } from "../hooks";
import { FileContextMenu, FileTreeMoreMenu, type FileContextMenuState } from "./FileContextMenu";
import { FilePreviewPane } from "./filePreview";
import { saveFileResume, takeFileResume, type FileView } from "./fileResume";
import {
  FileSearchResults,
  FilesEmptyEditor,
  LoadingSpin,
  OpeningFile,
  buildPreviewEntry,
  canReviewDeletedFile,
  makeDeletedPreviewFile,
  paneErrorText,
  resolvePreviewGitMeta,
  toHistoryItem,
  toReloadOpenOptions,
  toRequestOpenOptions,
  useFileReturnTarget,
  type OpenFileOptions,
  type PreviewEntry,
  type PreviewHistoryItem,
} from "./fileReviewHelpers";
import { formatFileMention } from "../../lib/format";
import { FileTree } from "./FileTree";
import { FilterInput } from "../../components/FilterInput";
import { OpenFileTabs } from "./OpenFileTabs";
import { useFilesTree } from "./useFilesTree";
import { useNavHistory, type NavLocation } from "./useNavHistory";
import styles from "./FilesTab.module.css";
import workbenchStyles from "./OpenFileTabs.module.css";
import chrome from "./workspaceChrome.module.css";

const SPLIT_WORKBENCH_MIN_WIDTH = 720;
const EDITOR_SAFE_MIN_WIDTH = 320;
const EMPTY_TABS: readonly OpenFileTab[] = [];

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
  const openTabs = useCodeReader((s) => s.scopes[scopeKey]?.tabs ?? EMPTY_TABS);
  const savedActivePath = useCodeReader((s) => s.scopes[scopeKey]?.activePath ?? null);
  const filesTreePinned = usePrefs((s) => s.filesTreePinned);
  const setPrefs = usePrefs((s) => s.set);

  const splitWorkbench = useMinWidth(rootRef, SPLIT_WORKBENCH_MIN_WIDTH);
  const narrow = useNarrow();
  const [resume] = useState(() => takeFileResume(scopeKey, savedActivePath));
  const [preview, setPreview] = useState<PreviewEntry | null>(
    resume && !resume.entry.needsReload ? resume.entry : null,
  );
  const [history, setHistory] = useState<PreviewHistoryItem[]>(resume?.history ?? []);
  const historyRef = useRef(history);
  const viewRef = useRef<FileView | null>(resume?.view ?? null);
  const resumeViewRef = useRef(resume?.view ?? null);
  const originNav = useFileReturnTarget(session.id, active, Boolean(preview), narrow);
  const [loadingFilePath, setLoadingFilePath] = useState<string | null>(null);
  const loadingFile = loadingFilePath !== null;
  const [openError, setOpenError] = useState<{
    path: string;
    text: string;
    opts?: OpenFileOptions;
  } | null>(null);
  const [ctxMenu, setCtxMenu] = useState<FileContextMenuState | null>(null);
  const previewRef = useRef<PreviewEntry | null>(null);
  previewRef.current = preview;
  const pendingReviewIdxRef = useRef<number | null>(null);
  const lastRevealedFileRef = useRef<string | null>(null);
  const previewJumpSeqRef = useRef(0);
  const navPushRef = useRef<(loc: NavLocation) => void>(() => undefined);

  const splitWorkbenchRef = useRef(splitWorkbench);
  splitWorkbenchRef.current = splitWorkbench;
  const pendingRequest = fileOpenRequest?.sessionId === session.id ? fileOpenRequest : null;
  const pendingPath = pendingRequest && !pendingRequest.kind ? pendingRequest.path : null;
  // 正在看或正要看的文件：还没读到内容时也算，窄栏不会先闪一下目录树。
  const openPath =
    preview?.file.path ?? pendingPath ?? loadingFilePath ?? openError?.path ?? savedActivePath;
  const showTree = splitWorkbench ? filesTreePinned : !openPath;
  const activeTabPath = preview?.file.path ?? savedActivePath;

  const onTreeDrag = useSplitPaneDrag({
    containerRef: rootRef,
    cssVar: "--files-tree-w",
    min: SIZE.filesTree.min,
    max: SIZE.filesTree.max,
    reserveRight: EDITOR_SAFE_MIN_WIDTH,
    disabled: !splitWorkbench || !showTree,
    getWidth: () => usePrefs.getState().filesTreeWidth,
    commitWidth: (filesTreeWidth) => setPrefs({ filesTreeWidth }),
  });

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
      opts?: OpenFileOptions & { skipNavHistory?: boolean },
    ): Promise<"ok" | "missing" | "failed" | "aborted"> => {
      const alive = guard.begin("file");
      fs.clearFocusDir();
      setLoadingFilePath(rel);
      setOpenError(null);
      const samePrev =
        opts?.keepHistory && previewRef.current?.file.path === rel ? previewRef.current : null;
      const applyPreview = (file: FileContent, deleted = false) => {
        const prev = previewRef.current;
        if (opts?.pushHistory && prev && prev.file.path !== file.path) {
          updateHistory([...historyRef.current.slice(-19), toHistoryItem(prev)]);
        } else if (!opts?.pushHistory && !opts?.keepHistory) {
          updateHistory([]);
        }
        if (!opts?.skipNavHistory) navPushRef.current({ path: file.path, line: opts?.line });
        const curSame = opts?.keepHistory && prev?.file.path === file.path ? prev : null;
        const existingTab = useCodeReader
          .getState()
          .scopes[scopeKey]?.tabs.find((t) => t.path === file.path);
        const { gitStatus, gitPath, gitStaged } = resolvePreviewGitMeta(
          file,
          fs.treeRef.current,
          opts?.entry,
          curSame,
          existingTab,
        );
        openCodeTab(scopeKey, {
          path: file.path,
          title: file.path.split(/[/\\]/).pop() || file.path,
          gitStatus,
          gitPath,
          gitStaged,
        });
        const nextJumpTick =
          opts?.jumpTick !== undefined ? (previewJumpSeqRef.current += 1) : undefined;
        setPreview(
          buildPreviewEntry(
            file,
            deleted,
            { gitStatus, gitPath, gitStaged },
            opts,
            curSame,
            nextJumpTick,
          ),
        );
      };
      try {
        const file = await readWorkspaceFile(session.id, rel);
        if (!alive()) return "aborted";
        applyPreview(file);
        return "ok";
      } catch (err) {
        if (!alive()) return "aborted";
        const code = toError(err).code;
        if (canReviewDeletedFile(opts, samePrev) && code === "path_not_found") {
          applyPreview(makeDeletedPreviewFile(rel), true);
          return "ok";
        }
        if (previewRef.current) reportError(err);
        else setOpenError({ path: rel, text: paneErrorText(err), opts });
        return code === "path_not_found" ? "missing" : "failed";
      } finally {
        if (alive()) setLoadingFilePath(null);
      }
    },
    [session.id, scopeKey, guard, fs.clearFocusDir, fs.treeRef, updateHistory],
  );

  const navHistory = useNavHistory({
    scopeKey,
    active,
    onNavigate: (target, _tick) => {
      const nextJumpTick = (previewJumpSeqRef.current += 1);
      if (previewRef.current?.file.path === target.path) {
        setPreview((p) =>
          p
            ? {
                ...p,
                line: target.line,
                endLine: target.line,
                initialDiff: p.deleted ? true : false,
                jumpTick: nextJumpTick,
              }
            : p,
        );
        return;
      }
      void openFile(target.path, {
        line: target.line,
        jumpTick: nextJumpTick,
        keepHistory: true,
        skipNavHistory: true,
      });
    },
  });
  navPushRef.current = navHistory.push;

  /** 关掉预览：当前文件不再算打开着，切走再回来也停在目录树。 */
  const closePreview = useCallback(() => {
    guard.invalidate("file");
    setLoadingFilePath(null);
    setOpenError(null);
    setPreview(null);
    resumeViewRef.current = null;
    setActiveCodeTab(scopeKey, null);
  }, [guard, scopeKey]);

  const focusTreePane = useCallback(
    (clearHistory: boolean) => {
      if (splitWorkbenchRef.current) {
        if (!usePrefs.getState().filesTreePinned)
          usePrefs.getState().set({ filesTreePinned: true });
        return;
      }
      closePreview();
      if (clearHistory) updateHistory([]);
    },
    [closePreview, updateHistory],
  );

  const revealDir = useCallback(
    async (dirPath: string) => {
      focusTreePane(true);
      await fs.revealDir(dirPath);
    },
    [focusTreePane, fs.revealDir],
  );

  const handleSearchSymbol = useCallback(
    (symbol: string) => {
      const trimmed = symbol.trim();
      if (!trimmed) return;
      focusTreePane(false);
      fs.setQuery(trimmed);
    },
    [focusTreePane, fs.setQuery],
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
        closePreview();
      }
    },
    [scopeKey, closePreview, openFile],
  );

  // 切走再回来：先显示离开时的内容，再按磁盘最新内容更新一次。
  const refreshedRef = useRef(!resume);
  useEffect(() => {
    if (!active || !connected || loadingFile || openError || pendingRequest) return;
    if (preview && refreshedRef.current) return;
    const entry = preview ?? resume?.entry;
    const path = preview?.file.path ?? savedActivePath;
    if (!path) return;
    refreshedRef.current = true;
    void openFile(
      path,
      entry?.file.path === path
        ? toReloadOpenOptions(entry, { skipNavHistory: true })
        : { keepHistory: true },
    );
  }, [
    active,
    connected,
    loadingFile,
    openError,
    pendingRequest,
    preview,
    resume,
    savedActivePath,
    openFile,
  ]);

  useLayoutEffect(
    () => () => saveFileResume(scopeKey, previewRef.current, historyRef.current, viewRef.current),
    [scopeKey],
  );

  useEffect(() => {
    if (!preview) {
      lastRevealedFileRef.current = null;
      return;
    }
    if (!connected || !active || !showTree) return;
    const revealKey = `${preview.file.path}\0${preview.jumpTick ?? ""}`;
    if (lastRevealedFileRef.current === revealKey) return;
    lastRevealedFileRef.current = revealKey;
    void fs.revealFile(preview.file.path, { deleted: preview.deleted });
  }, [
    connected,
    active,
    showTree,
    preview?.file.path,
    preview?.jumpTick,
    preview?.deleted,
    fs.revealFile,
  ]);

  useEffect(() => {
    if (!fileOpenRequest || fileOpenRequest.sessionId !== session.id) return;
    clearFileOpenRequest(fileOpenRequest.tick);
    resumeViewRef.current = null;
    if (fileOpenRequest.returnTo) originNav.setReturnTo(fileOpenRequest.returnTo);
    if (fileOpenRequest.kind === "dir") {
      void revealDir(fileOpenRequest.path);
      return;
    }
    if (fileOpenRequest.kind === "search") {
      handleSearchSymbol(fileOpenRequest.path);
      return;
    }
    void openFile(fileOpenRequest.path, toRequestOpenOptions(fileOpenRequest));
  }, [fileOpenRequest, session.id, openFile, revealDir, handleSearchSymbol, originNav.setReturnTo]);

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
    const stack = historyRef.current;
    const prev = stack.at(-1);
    if (!prev) {
      closePreview();
      originNav.consumeReturn();
      return;
    }
    guard.invalidate("file");
    setLoadingFilePath(null);
    const nextStack = stack.slice(0, -1);
    updateHistory(nextStack);
    if (prev.needsReload) {
      void openFile(
        prev.file.path,
        toReloadOpenOptions(prev, { preserveJumpTick: true, skipNavHistory: true }),
      ).then((status) => {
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
    setActiveCodeTab(scopeKey, prev.file.path);
    setPreview(
      prev.jumpTick !== undefined || prev.line !== undefined
        ? { ...prev, jumpTick: (previewJumpSeqRef.current += 1) }
        : prev,
    );
  };

  const handleOpenEntry = useCallback(
    (entry: FileEntry) => {
      originNav.setReturnTo(null);
      void openFile(entry.path, { entry });
    },
    [openFile, originNav.setReturnTo],
  );

  const showTabBar = splitWorkbench
    ? openTabs.length > 0
    : !narrow && Boolean(preview) && openTabs.length >= 2;
  const editorClass = splitWorkbench ? workbenchStyles.editorArea : chrome.paneCol;
  const treeClass = splitWorkbench
    ? `${workbenchStyles.treeSidebar} ${styles.treeRoot}`
    : `${workbenchStyles.singleTree} ${styles.treeRoot}`;

  return (
    <div
      ref={rootRef}
      className={chrome.root}
      data-split-workbench={splitWorkbench ? "true" : undefined}
    >
      <div className={splitWorkbench ? workbenchStyles.workbench : chrome.paneCol}>
        <div hidden={!showTree} className={treeClass}>
          <div className={`${chrome.paneHeader} ${styles.treeHeader}`}>
            <FilterInput
              grow
              value={fs.query}
              placeholder="搜索"
              clearLabel="清空搜索"
              onChange={fs.setQuery}
            />
            <FileTreeMoreMenu
              sessionId={session.id}
              hasCwd={Boolean(session.cwd)}
              active={active && showTree}
              dirtyOnly={fs.dirtyOnly}
              showHidden={fs.showHidden}
              canCollapse={fs.hasExpanded && !fs.matches}
              onToggleDirtyOnly={fs.toggleDirtyOnly}
              onToggleShowHidden={() => fs.setShowHidden((v) => !v)}
              onCollapseAll={fs.collapseAllDirs}
              onRefresh={fs.refreshOpenDirs}
            />
          </div>

          <div ref={listScrollRef} className={`${chrome.paneList} ${styles.list}`}>
            <div className={styles.treeCard}>
              {fs.searching ? (
                <div className={chrome.paneEmpty}>正在搜索…</div>
              ) : fs.matches ? (
                <FileSearchResults
                  matches={fs.matches}
                  partial={fs.partial}
                  tree={fs.tree}
                  onOpen={(path, line, entry) => {
                    originNav.setReturnTo(null);
                    void openFile(path, { line, entry, jumpTick: 1 });
                  }}
                />
              ) : (
                <FileTree
                  pages={fs.pages}
                  errors={fs.errors}
                  onMore={fs.loadMore}
                  tree={fs.tree}
                  expanded={fs.expanded}
                  loadingDir={fs.loadingDir}
                  filter={fs.filter}
                  visible={showTree}
                  focusDir={fs.focusDir}
                  activeFilePath={splitWorkbench ? activeTabPath : null}
                  revealFileTick={fs.revealTick}
                  scrollRef={listScrollRef}
                  onToggle={fs.toggleDirChain}
                  onOpen={handleOpenEntry}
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
        </div>

        {splitWorkbench && showTree ? (
          <div
            className={chrome.splitDrag}
            role="separator"
            aria-orientation="vertical"
            aria-label="调整目录树宽度"
            onPointerDown={onTreeDrag}
          />
        ) : null}

        <div hidden={!splitWorkbench && showTree} className={editorClass}>
          {showTabBar && !preview ? (
            <OpenFileTabs
              tabs={openTabs}
              activePath={activeTabPath}
              compact={!splitWorkbench}
              onSelect={handleSelectTab}
              onClose={handleCloseTab}
            />
          ) : null}
          {loadingFile && preview ? <LoadingSpin floating /> : null}
          {preview ? (
            <FilePreviewPane
              sessionId={session.id}
              scopeKey={scopeKey}
              embeddedInSplit={splitWorkbench}
              treePinned={filesTreePinned}
              onToggleTree={splitWorkbench ? toggleTreePinned : undefined}
              inlineTabs={
                showTabBar ? (
                  <OpenFileTabs
                    tabs={openTabs}
                    activePath={activeTabPath}
                    compact={!splitWorkbench}
                    inline
                    onSelect={handleSelectTab}
                    onClose={handleCloseTab}
                  />
                ) : undefined
              }
              resumeView={
                resume?.entry.file.path === preview.file.path ? resumeViewRef.current : null
              }
              onViewChange={(view) => {
                viewRef.current = view;
              }}
              onRecordNav={navHistory.push}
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
              backTitle={originNav.backTitle}
              showSplitBack={originNav.showSplitBack}
              active={active}
              onBack={handlePreviewBack}
              onStepReview={preview.review ? handleStepReview : undefined}
              onSelectDir={(dir) => {
                originNav.setReturnTo(null);
                void revealDir(dir);
              }}
              onRefresh={() =>
                void openFile(
                  preview.file.path,
                  toReloadOpenOptions(preview, { forceDiffOnDeleted: true }),
                )
              }
            />
          ) : openPath && (loadingFile || openError || pendingPath || !splitWorkbench) ? (
            <OpeningFile
              path={openPath}
              active={active}
              error={openError?.text}
              backTitle={originNav.backTitle}
              onBack={splitWorkbench ? undefined : handlePreviewBack}
              onRetry={() => void openFile(openPath, { ...openError?.opts, keepHistory: true })}
            />
          ) : splitWorkbench ? (
            <FilesEmptyEditor treePinned={filesTreePinned} onToggleTree={toggleTreePinned} />
          ) : null}
        </div>
      </div>
    </div>
  );
}
