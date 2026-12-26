// 工作区「文件」标签页：VS Code 风格目录树（Git 状态着色/冒泡、忽略置灰、单子目录合并、隐藏文件切换、缩进引导线与路径引用）。

import { useCallback, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { reportError, toError } from "../../state/errors";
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
import { ReviewBatchDock } from "./ReviewQuoteBar";
import { useFilesTree } from "./useFilesTree";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

const MAX_HISTORY_CONTENT_CHARS = 256 * 1024;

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
  const listScrollRef = useRef<HTMLDivElement | null>(null);
  const connected = useMesh((s) => s.connection.state === "connected");
  const archived = useMesh((s) =>
    Boolean(s.sessions.find((item) => item.id === session.id)?.archived),
  );
  const guard = useHubSlotGuard(hubId);
  const fileOpenRequest = useMesh((s) => s.fileOpenRequest);

  const [preview, setPreview] = useState<PreviewEntry | null>(null);
  const [history, setHistory] = useState<PreviewHistoryItem[]>([]);
  const historyRef = useRef<PreviewHistoryItem[]>([]);
  const [loadingFile, setLoadingFile] = useState(false);
  const [ctxMenu, setCtxMenu] = useState<FileContextMenuState | null>(null);
  const previewRef = useRef<PreviewEntry | null>(null);
  previewRef.current = preview;
  const pendingReviewIdxRef = useRef<number | null>(null);

  const updateHistory = useCallback((next: PreviewHistoryItem[]) => {
    historyRef.current = next;
    setHistory(next);
  }, []);

  const fs = useFilesTree({ session, connected, active, treeVisible: !preview, guard });

  useEffect(() => {
    if (!active || preview) setCtxMenu(null);
  }, [active, preview]);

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
        setPreview({
          file,
          deleted,
          line: opts?.line,
          endLine: opts?.endLine,
          gitStatus: file.git_status ?? meta?.git_status,
          gitPath: file.git_path ?? meta?.git_path,
          gitStaged: Boolean(file.git_staged || meta?.git_staged),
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
    [session.id, guard, fs.clearFocusDir, fs.treeRef, updateHistory],
  );

  const revealDir = useCallback(
    async (dirPath: string) => {
      guard.invalidate("file");
      setPreview(null);
      updateHistory([]);
      setLoadingFile(false);
      await fs.revealDir(dirPath);
    },
    [guard, fs.revealDir, updateHistory],
  );

  useEffect(() => {
    if (!fileOpenRequest || fileOpenRequest.sessionId !== session.id) return;
    clearFileOpenRequest(fileOpenRequest.tick);
    if (fileOpenRequest.kind === "dir") {
      void revealDir(fileOpenRequest.path);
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
  }, [fileOpenRequest, session.id, openFile, revealDir]);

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

  return (
    <>
      {loadingFile && preview ? (
        <div className={styles.diffNotice} role="status" aria-live="polite">
          正在读取文件…
        </div>
      ) : null}
      {preview ? (
        <FilePreviewPane
          key={`${preview.file.path}:${Boolean(preview.initialDiff)}:${Boolean(preview.deleted)}`}
          sessionId={session.id}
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
      ) : null}
      <div hidden={Boolean(preview)} className={`${chrome.root} ${styles.treeRoot}`}>
        <div className={`${chrome.paneHeader} ${styles.treeHeader}`}>
          <FilterInput
            grow
            value={fs.query}
            placeholder="搜索文件或内容…"
            clearLabel="清空搜索"
            onChange={fs.setQuery}
          />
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
          {!preview ? <EditorOpenMenu sessionId={session.id} /> : null}
          <IconButton title="刷新目录" onClick={fs.refreshOpenDirs}>
            <Icon name="refresh" size={14} />
          </IconButton>
        </div>

        <div ref={listScrollRef} className={`${chrome.paneList} ${styles.list}`}>
          <div className={styles.treeCard}>
            {loadingFile && !preview ? <div className={chrome.paneEmpty}>正在读取文件…</div> : null}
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
                visible={!preview}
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
        <ReviewBatchDock sessionId={session.id} />
      </div>
    </>
  );
}
