// Git 提交详情、分支总改动与未提交差异视图：支持忽略空白（-w）、选行引用、批量批注回流与一键跳原文件预览。

import { memo, useCallback, useEffect, useMemo, useState } from "react";
import { DiffLines, type DiffLineClickInfo } from "../../components/DiffLines";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import { relAgo } from "../../state/format";
import { nextLineSelection, type LineSelection } from "../../state/reviewAnnotations";
import { toast } from "../../state/store";
import type { GitCommitDetail as GitCommitDetailData } from "../../state/types";
import { copyText, insertToComposer, openWorkspaceDir, openWorkspaceFile } from "../../state/ui";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { formatFileMention, gitStatusLabel } from "./filesTreeHelpers";
import { FilterInput } from "./FilterInput";
import { IgnoreWsToggle } from "./GitHeaderExtras";
import { filterDiffByFile } from "./gitGraph";
import { PathBreadcrumbs } from "./PathBreadcrumbs";
import { ReviewBatchDock, ReviewSelectionBar } from "./ReviewQuoteBar";
import layout from "../../components/layout.module.css";
import styles from "./GitTab.module.css";
import chrome from "./workspaceChrome.module.css";

export const GitDirtyDiffPane = memo(function GitDirtyDiffPane(props: {
  sessionId: string;
  title: string;
  path: string | null;
  staged?: boolean;
  embedded?: boolean;
  repoPrefix?: string;
  diff: string;
  truncated: boolean;
  ignoreWhitespace: boolean;
  onToggleIgnoreWhitespace: () => void;
  onClose?: () => void;
  note?: string | null;
}) {
  const { sessionId, path, staged, embedded, repoPrefix, diff, truncated, ignoreWhitespace } =
    props;
  const [selection, setSelection] = useState<LineSelection | null>(null);

  useEffect(() => {
    setSelection(null);
  }, [path, diff, ignoreWhitespace]);

  const handleLineClick = useCallback((info: DiffLineClickInfo) => {
    setSelection((prev) => nextLineSelection(prev, info.filePath, info.line, info.shiftKey));
  }, []);

  const handleOpenFile = useCallback(
    (targetPath: string) =>
      openWorkspaceFile(sessionId, repoPathToWorkspacePath(targetPath, repoPrefix)),
    [sessionId, repoPrefix],
  );

  return (
    <div className={embedded ? chrome.paneFlex : chrome.root}>
      {embedded ? null : (
        <div className={chrome.paneHeader}>
          {props.onClose ? (
            <IconButton title="返回" onClick={props.onClose}>
              <Icon name="back" size={14} />
            </IconButton>
          ) : null}
          <PathBreadcrumbs
            path={props.title}
            onSelectDir={
              path && props.title === path && !repoPrefix
                ? (dir) => openWorkspaceDir(sessionId, dir)
                : undefined
            }
          />
          {staged ? <Tag accent>已暂存</Tag> : null}
          <IgnoreWsToggle active={ignoreWhitespace} onToggle={props.onToggleIgnoreWhitespace} />
          {path ? (
            <>
              <Button size="xs" onClick={() => handleOpenFile(path)}>
                打开文件
              </Button>
              <Button
                size="xs"
                onClick={() => {
                  const mention = formatFileMention(path);
                  insertToComposer(sessionId, mention);
                  toast(`已插入引用 ${mention}`, "check");
                }}
              >
                引用
              </Button>
            </>
          ) : null}
        </div>
      )}
      {selection ? (
        <ReviewSelectionBar
          sessionId={sessionId}
          selection={selection}
          onClear={() => setSelection(null)}
        />
      ) : null}
      <div className={styles.detailBody}>
        {truncated ? <div className={styles.sectionLabel}>前 256 KB</div> : null}
        {props.note ? <div className={chrome.paneEmpty}>{props.note}</div> : null}
        {diff ? (
          <DiffLines
            diff={diff}
            filePath={path ?? ""}
            selectable
            selectedRange={
              selection
                ? {
                    filePath: selection.path,
                    startLine: selection.startLine,
                    endLine: selection.endLine,
                  }
                : null
            }
            onLineClick={handleLineClick}
            onOpenFile={handleOpenFile}
          />
        ) : !props.note ? (
          <div className={chrome.paneEmpty}>
            {ignoreWhitespace ? "忽略空白后无文本差异" : "无文本差异"}
          </div>
        ) : null}
      </div>
      <ReviewBatchDock sessionId={sessionId} />
    </div>
  );
});

export const GitCommitDetailPane = memo(function GitCommitDetailPane(props: {
  sessionId: string;
  detail: GitCommitDetailData;
  repoPrefix?: string;
  refs: readonly string[];
  now: number;
  detailFile: string | null;
  detailFileFilter: string;
  detailFileDiffs: Record<string, { diff: string; truncated: boolean }>;
  loadingFileDiff: boolean;
  detailFileErr: string | null;
  ignoreWhitespace: boolean;
  onToggleIgnoreWhitespace: () => void;
  onClose: () => void;
  onSelectFile: (path: string | null) => void;
  onFileFilterChange: (value: string) => void;
}) {
  const {
    sessionId,
    detail,
    repoPrefix,
    refs,
    now,
    detailFile,
    detailFileFilter,
    detailFileDiffs,
    loadingFileDiff,
    detailFileErr,
    ignoreWhitespace,
  } = props;
  const [selection, setSelection] = useState<LineSelection | null>(null);

  useEffect(() => {
    setSelection(null);
  }, [detail.sha, detailFile, ignoreWhitespace]);

  const detailFileKeyword = detailFileFilter.trim().toLowerCase();
  const visibleDetailFiles = useMemo(() => {
    if (!detailFileKeyword) return detail.files;
    return detail.files.filter((f) => f.path.toLowerCase().includes(detailFileKeyword));
  }, [detail.files, detailFileKeyword]);

  const useRemoteFile = Boolean(detailFile && detail.truncated);
  const remoteFile = useRemoteFile && detailFile ? detailFileDiffs[detailFile] : undefined;
  const filteredDiff = useMemo(
    () => (useRemoteFile ? null : filterDiffByFile(detail.diff, detailFile)),
    [useRemoteFile, detail.diff, detailFile],
  );
  const shownDiff = useRemoteFile ? (remoteFile?.diff ?? null) : filteredDiff;
  const shownTruncated = useRemoteFile ? Boolean(remoteFile?.truncated) : detail.truncated;

  const handleLineClick = useCallback((info: DiffLineClickInfo) => {
    setSelection((prev) => nextLineSelection(prev, info.filePath, info.line, info.shiftKey));
  }, []);

  const handleOpenFile = useCallback(
    (targetPath: string) =>
      openWorkspaceFile(sessionId, repoPathToWorkspacePath(targetPath, repoPrefix)),
    [sessionId, repoPrefix],
  );

  return (
    <div className={chrome.root}>
      <div className={chrome.paneHeader}>
        <IconButton title="返回" onClick={props.onClose}>
          <Icon name="back" size={14} />
        </IconButton>
        <button
          type="button"
          className={styles.detailSha}
          title="复制完整 SHA"
          onClick={() => copyText(detail.sha, "已复制 SHA")}
        >
          {detail.sha.slice(0, 8)}
        </button>
        <span className={styles.detailMeta}>
          {detail.author} · {relAgo(detail.timestamp, now)}
        </span>
        <IgnoreWsToggle active={ignoreWhitespace} onToggle={props.onToggleIgnoreWhitespace} />
      </div>
      {selection ? (
        <ReviewSelectionBar
          sessionId={sessionId}
          selection={selection}
          onClear={() => setSelection(null)}
        />
      ) : null}
      <div className={styles.detailBody}>
        <div className={styles.detailMsg}>{detail.message}</div>
        {refs.map((ref) => (
          <span key={ref} className={styles.detailRef}>
            {ref}
          </span>
        ))}
        <div className={styles.sectionLabel}>
          变更文件 ({detail.files.length})
          {detailFile ? (
            <button
              type="button"
              className={styles.clearFilter}
              onClick={() => props.onSelectFile(null)}
            >
              查看全部
            </button>
          ) : null}
        </div>
        {detail.files.length >= 6 ? (
          <FilterInput
            variant="compact"
            className={styles.inlineFilter}
            value={detailFileFilter}
            placeholder="筛选变更文件…"
            clearLabel="清空文件筛选"
            onChange={props.onFileFilterChange}
          />
        ) : null}
        <div className={styles.fileList}>
          {visibleDetailFiles.map((f) => (
            <div key={f.path} className={styles.fileRowWrap}>
              <button
                type="button"
                className={
                  detailFile === f.path ? `${styles.fileRow} ${styles.fileRowOn}` : styles.fileRow
                }
                onClick={() => props.onSelectFile(f.path)}
              >
                <span
                  className={styles.fileStatus}
                  data-st={f.status}
                  title={gitStatusLabel(f.status)}
                  aria-label={gitStatusLabel(f.status)}
                >
                  {f.status}
                </span>
                <span className={layout.truncateFlex}>{f.path}</span>
                <span className={styles.fileStat}>
                  +{f.additions} -{f.deletions}
                </span>
              </button>
              <IconButton title="在文件面板打开" onClick={() => handleOpenFile(f.path)}>
                <Icon name="external" size={12} />
              </IconButton>
              <IconButton
                title="引用文件路径"
                onClick={() => {
                  const mention = formatFileMention(f.path);
                  insertToComposer(sessionId, mention);
                  toast(`已插入引用 ${mention}`, "check");
                }}
              >
                <Icon name="inter" size={12} />
              </IconButton>
            </div>
          ))}
        </div>
        <div className={styles.sectionLabel}>Diff{shownTruncated ? "（前 256 KB）" : ""}</div>
        {useRemoteFile && loadingFileDiff && !remoteFile ? (
          <div className={chrome.paneEmpty}>正在加载文件 Diff…</div>
        ) : useRemoteFile && detailFileErr && !remoteFile ? (
          <div className={chrome.paneEmpty}>{detailFileErr}</div>
        ) : shownDiff === null ? (
          <div className={chrome.paneEmpty}>未找到该文件的文本差异</div>
        ) : shownDiff ? (
          <DiffLines
            diff={shownDiff}
            filePath={detailFile ?? ""}
            selectable
            selectedRange={
              selection
                ? {
                    filePath: selection.path,
                    startLine: selection.startLine,
                    endLine: selection.endLine,
                  }
                : null
            }
            onLineClick={handleLineClick}
            onOpenFile={handleOpenFile}
          />
        ) : (
          <div className={chrome.paneEmpty}>
            {ignoreWhitespace ? "忽略空白后无文本差异" : "无文本差异"}
          </div>
        )}
      </div>
      <ReviewBatchDock sessionId={sessionId} />
    </div>
  );
});
