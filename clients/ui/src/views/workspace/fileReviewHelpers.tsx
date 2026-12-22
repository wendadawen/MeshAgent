// 回合多文件连续审阅条、已删除文件占位构造与 Git 仓库子目录路径换算辅助。

import { memo } from "react";
import { Icon } from "../../components/Icon";
import { Button } from "../../components/controls";
import type {
  FileContent,
  FileEntry,
  FileOpenRequest,
  FileSearchMatch,
  ReviewFileItem,
} from "../../state/types";
import { findTreeEntry, useSymbolIcons } from "./filesTreeHelpers";
import layout from "../../components/layout.module.css";
import styles from "./FileDiffView.module.css";
import tabStyles from "./FilesTab.module.css";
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

/** 将 Git 仓库根相对路径换算为当前会话工作目录相对路径（兼容子目录会话与兄弟目录文件）。 */
export function repoPathToWorkspacePath(repoPath: string, repoPrefix?: string): string {
  const clean = repoPath.trim().replace(/^\/+/, "");
  const prefix = repoPrefix?.trim().replace(/^\/+|\/+$/g, "") ?? "";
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

export const FileSearchResults = memo(function FileSearchResults(props: {
  matches: readonly FileSearchMatch[];
  tree: Record<string, FileEntry[]>;
  onOpen: (path: string, line: number | undefined, entry: FileEntry | undefined) => void;
}) {
  const icons = useSymbolIcons();
  if (props.matches.length === 0) {
    return <div className={chrome.paneEmpty}>未找到匹配项</div>;
  }
  return (
    <>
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

export const FileReviewBar = memo(function FileReviewBar(props: {
  review: ReviewSessionContext;
  onStep: (delta: -1 | 1) => void;
}) {
  const { review, onStep } = props;
  const total = review.files.length;
  if (total < 2) return null;
  const current = review.files[review.index];
  const hasPrev = review.index > 0;
  const hasNext = review.index < total - 1;
  const shortName = current?.path.split("/").at(-1) ?? "";
  return (
    <div className={styles.reviewBar} data-review-bar>
      <div className={styles.reviewInfo}>
        <span className={styles.reviewCount}>
          {review.index + 1} / {total}
        </span>
        <span className={styles.reviewHint} title={current?.path}>
          本轮变更 · {shortName}
        </span>
      </div>
      <div className={styles.reviewActs}>
        <Button
          size="xs"
          variant="ghost"
          disabled={!hasPrev}
          onClick={() => onStep(-1)}
          aria-label="上一个变更文件"
        >
          <Icon name="back" size={12} />
          上一个
        </Button>
        <Button
          size="xs"
          variant="ghost"
          disabled={!hasNext}
          onClick={() => onStep(1)}
          aria-label="下一个变更文件"
        >
          下一个
          <Icon name="chevR" size={12} />
        </Button>
      </div>
    </div>
  );
});
