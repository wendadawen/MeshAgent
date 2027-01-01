// 回合多文件审阅上下文、已删除文件占位构造与 Git 仓库子目录路径换算辅助。

import { memo, useCallback, useEffect, useRef, useState } from "react";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { restoreWorkspaceReturnTarget, workspaceReturnLabel } from "../../state/ui";
import type { WorkspaceReturnTarget } from "../../state/types";
import { Icon } from "../../components/Icon";
import type {
  FileContent,
  FileEntry,
  FileOpenRequest,
  FileSearchMatch,
  ReviewFileItem,
} from "../../state/types";
import { findTreeEntry, useSymbolIcons } from "./filesTreeHelpers";
import layout from "../../components/layout.module.css";
import { isMacPlatform } from "./useNavHistory";
import tabStyles from "./FilesTab.module.css";
import workbenchStyles from "./OpenFileTabs.module.css";
import chrome from "./workspaceChrome.module.css";

export interface ReviewSessionContext {
  files: ReviewFileItem[];
  index: number;
  gitBaseSha?: string;
  gitHeadSha?: string;
}

export interface PreviewEntry {
  file: FileContent;
  deleted?: boolean;
  line?: number;
  endLine?: number;
  gitStatus?: string;
  gitPath?: string;
  gitStaged?: boolean;
  gitBaseSha?: string;
  gitHeadSha?: string;
  initialDiff?: boolean;
  fallbackDiff?: string;
  review?: ReviewSessionContext;
  jumpTick?: number;
}

export interface OpenFileOptions {
  line?: number;
  endLine?: number;
  pushHistory?: boolean;
  keepHistory?: boolean;
  entry?: FileEntry;
  initialDiff?: boolean;
  fallbackDiff?: string;
  gitBaseSha?: string;
  gitHeadSha?: string;
  review?: ReviewSessionContext;
  jumpTick?: number;
}

export type PreviewHistoryItem = PreviewEntry & { needsReload?: boolean };

const MAX_HISTORY_CONTENT_CHARS = 256 * 1024;

export function toHistoryItem(entry: PreviewEntry): PreviewHistoryItem {
  const payloadChars = entry.file.content.length + (entry.file.data_base64?.length ?? 0);
  if (payloadChars <= MAX_HISTORY_CONTENT_CHARS) return entry;
  return {
    ...entry,
    file: { ...entry.file, content: "", data_base64: null },
    needsReload: true,
  };
}

export function canReviewDeletedFile(
  opts: OpenFileOptions | undefined,
  samePrev: PreviewEntry | null,
): boolean {
  return Boolean(
    opts?.initialDiff ||
    opts?.fallbackDiff ||
    opts?.review ||
    samePrev?.deleted ||
    samePrev?.initialDiff ||
    samePrev?.fallbackDiff ||
    samePrev?.review,
  );
}

/** 解析文件预览与标签页 Git 状态：目录未展开且读接口未附带 git_status 时保留已有标签/同文件状态。 */
export function resolvePreviewGitMeta(
  file: FileContent,
  tree: Record<string, FileEntry[]>,
  optsEntry: FileEntry | undefined,
  curSame: PreviewEntry | null,
  existingTab: { gitStatus?: string; gitPath?: string; gitStaged?: boolean } | undefined,
): { gitStatus?: string; gitPath?: string; gitStaged: boolean } {
  const slash = file.path.lastIndexOf("/");
  const parentDir = slash >= 0 ? file.path.slice(0, slash) : "";
  const parentLoaded = Object.prototype.hasOwnProperty.call(tree, parentDir);
  const meta = optsEntry ?? findTreeEntry(tree, file.path);
  const hasFreshGit = file.git_status !== undefined || meta?.git_status !== undefined;
  const fallback = !parentLoaded ? (curSame ?? existingTab) : undefined;
  const gitStatus = file.git_status ?? meta?.git_status ?? fallback?.gitStatus;
  const gitPath = file.git_path ?? meta?.git_path ?? fallback?.gitPath;
  const gitStaged = hasFreshGit
    ? Boolean(file.git_status !== undefined ? file.git_staged : meta?.git_staged)
    : Boolean(fallback?.gitStaged);
  return { gitStatus, gitPath, gitStaged };
}

/** 构造已删除文件的只读占位模型，使删文件从变更卡或 Git 点击后直接进入 Diff 审阅而不被 404 阻断。 */
export function makeDeletedPreviewFile(path: string): FileContent {
  return {
    path,
    content: "",
    truncated: false,
    binary: false,
    size: 0,
    mime_type: null,
    data_base64: null,
    git_status: "D",
    git_staged: false,
  };
}

/** 校验仓库相对路径不包含控制符、绝对前缀、盘符、波浪号或 `..` 越界段。 */
export function isSafeRepoRelativePath(raw: string): boolean {
  if (!raw || /[\u0000-\u001f\u007f]/.test(raw)) return false;
  if (raw.startsWith("/") || raw.startsWith("\\") || raw.startsWith("~")) return false;
  if (/^[a-zA-Z]:/.test(raw)) return false;
  return raw.split(/[\\/]/).every((seg) => seg !== "..");
}

/** 将 Git 仓库根相对路径换算为当前会话工作目录相对路径（兼容子目录会话、兄弟目录与首尾含空格文件名）。 */
export function repoPathToWorkspacePath(repoPath: string, repoPrefix?: string): string {
  if (!isSafeRepoRelativePath(repoPath)) return "";
  const clean = repoPath.replace(/^\/+/, "");
  const prefix = repoPrefix?.replace(/^\/+|\/+$/g, "") ?? "";
  if (!prefix || !clean) return clean;
  if (clean === prefix) return ".";
  if (clean.startsWith(`${prefix}/`)) return clean.slice(prefix.length + 1);
  const depth = prefix.split("/").filter(Boolean).length;
  return `${"../".repeat(depth)}${clean}`;
}

export function reviewContextFromRequest(req: FileOpenRequest): ReviewSessionContext | undefined {
  if (!req.reviewFiles || req.reviewFiles.length === 0) return undefined;
  return {
    files: req.reviewFiles,
    index: Math.max(0, Math.min(req.reviewIndex ?? 0, req.reviewFiles.length - 1)),
    gitBaseSha: req.gitBaseSha,
    gitHeadSha: req.gitHeadSha,
  };
}

/** 宽屏双栏空编辑器占位：极简快捷键提示，未固定目录树时提供展开入口。 */
export function FilesEmptyEditor(props: {
  loading: boolean;
  treePinned: boolean;
  onToggleTree: () => void;
}) {
  if (props.loading) {
    return <div className={chrome.paneEmpty}>正在读取文件…</div>;
  }
  return (
    <div className={workbenchStyles.emptyEditor} data-files-empty="">
      <Icon name="file" size={20} className={workbenchStyles.emptyIcon} />
      <kbd className={workbenchStyles.kbd}>{isMacPlatform() ? "⌘P" : "Ctrl+P"}</kbd>
      {!props.treePinned ? (
        <button
          type="button"
          className={workbenchStyles.emptyActionBtn}
          onClick={props.onToggleTree}
        >
          <Icon name="sidebar" size={14} />
          <span>展开目录树</span>
        </button>
      ) : null}
    </div>
  );
}

/** 构造预览条目并同步合并同文件上下文与跳转序号。 */
export function buildPreviewEntry(
  file: FileContent,
  deleted: boolean,
  meta: { gitStatus?: string; gitPath?: string; gitStaged: boolean },
  opts: OpenFileOptions | undefined,
  curSame: PreviewEntry | null,
  jumpTick: number | undefined,
): PreviewEntry {
  return {
    file,
    deleted,
    line: opts?.line,
    endLine: opts?.endLine,
    gitStatus: meta.gitStatus,
    gitPath: meta.gitPath,
    gitStaged: meta.gitStaged,
    gitBaseSha: opts?.gitBaseSha ?? curSame?.gitBaseSha,
    gitHeadSha: opts?.gitHeadSha ?? curSame?.gitHeadSha,
    initialDiff: deleted ? true : (opts?.initialDiff ?? curSame?.initialDiff),
    fallbackDiff: opts?.fallbackDiff ?? curSame?.fallbackDiff,
    review: opts?.review ?? curSame?.review,
    jumpTick,
  };
}

/** 从已有预览或历史条目生成重读参数，统一保留 Diff / 审阅 / 跳转上下文。 */
export function toReloadOpenOptions(
  entry: PreviewEntry,
  extra?: { skipNavHistory?: boolean; preserveJumpTick?: boolean; forceDiffOnDeleted?: boolean },
): OpenFileOptions & { skipNavHistory?: boolean } {
  return {
    line: entry.line,
    endLine: entry.endLine,
    gitBaseSha: entry.gitBaseSha,
    gitHeadSha: entry.gitHeadSha,
    initialDiff: extra?.forceDiffOnDeleted && entry.deleted ? true : entry.initialDiff,
    fallbackDiff: entry.fallbackDiff,
    review: entry.review,
    jumpTick: extra?.preserveJumpTick ? entry.jumpTick : undefined,
    keepHistory: true,
    skipNavHistory: extra?.skipNavHistory,
  };
}

/** 追踪外部跨页跳进文件工作区的来源，并在切走标签或目录树系统返回时精准回退。 */
export function useFileReturnTarget(
  sessionId: string,
  active: boolean,
  hasPreview: boolean,
  narrow: boolean,
) {
  const [returnTo, setReturnTo] = useState<WorkspaceReturnTarget | null>(null);
  const ref = useRef<WorkspaceReturnTarget | null>(null);
  ref.current = returnTo;

  useEffect(() => {
    if (!active) setReturnTo(null);
  }, [active]);

  useEffect(() => {
    if (!active || hasPreview || !returnTo || returnTo.kind !== "tab") return;
    return registerBackHandler(() => {
      const origin = ref.current;
      if (!origin) return false;
      setReturnTo(null);
      restoreWorkspaceReturnTarget(sessionId, origin, narrow);
      return true;
    }, BACK_PRIORITY.view);
  }, [active, hasPreview, returnTo, sessionId, narrow]);

  const consumeReturn = useCallback(() => {
    const origin = ref.current;
    if (!origin) return false;
    setReturnTo(null);
    restoreWorkspaceReturnTarget(sessionId, origin, narrow);
    return true;
  }, [sessionId, narrow]);

  return {
    returnTo,
    setReturnTo,
    consumeReturn,
    backTitle: returnTo ? workspaceReturnLabel(returnTo) : undefined,
    showSplitBack: returnTo?.kind === "tab",
  };
}

/** 从外部文件打开请求构造 `openFile` 参数。 */
export function toRequestOpenOptions(req: FileOpenRequest): OpenFileOptions {
  return {
    line: req.line,
    endLine: req.endLine,
    initialDiff: req.initialDiff,
    fallbackDiff: req.fallbackDiff,
    gitBaseSha: req.gitBaseSha,
    gitHeadSha: req.gitHeadSha,
    review: reviewContextFromRequest(req),
    jumpTick: req.tick,
    pushHistory: true,
  };
}

export const FileSearchResults = memo(function FileSearchResults(props: {
  matches: readonly FileSearchMatch[];
  partial: boolean;
  tree: Record<string, FileEntry[]>;
  onOpen: (path: string, line: number | undefined, entry: FileEntry | undefined) => void;
}) {
  const icons = useSymbolIcons();
  if (props.matches.length === 0) {
    return (
      <div className={chrome.paneEmpty}>
        {props.partial ? "未搜完，请缩小范围" : "未找到匹配项"}
      </div>
    );
  }
  return (
    <>
      {props.partial ? <div className={tabStyles.matchPreview}>仅显示部分结果</div> : null}
      {props.matches.map((m, i) => {
        const known = findTreeEntry(props.tree, m.path);
        return (
          <button
            key={`${m.path}-${m.line ?? 0}-${i}`}
            type="button"
            className={tabStyles.matchRow}
            onClick={() => props.onOpen(m.path, m.line ?? undefined, known)}
          >
            <span className={tabStyles.matchPath}>
              <span className={tabStyles.fileIco}>
                {icons ? (
                  <icons.FileIcon
                    fileName={m.path.split("/").pop() ?? m.path}
                    autoAssign
                    width={14}
                    height={14}
                  />
                ) : null}
              </span>
              <span className={layout.truncate}>
                {m.path}
                {m.line ? `:L${m.line}` : ""}
              </span>
              {known?.git_status ? (
                <span className={tabStyles.gitBadge} data-git={known.git_status}>
                  {known.git_status}
                </span>
              ) : null}
            </span>
            {m.preview ? <span className={tabStyles.matchPreview}>{m.preview}</span> : null}
          </button>
        );
      })}
    </>
  );
});
