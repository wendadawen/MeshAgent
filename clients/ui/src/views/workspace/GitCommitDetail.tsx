// Git 提交详情与未提交差异视图：从 GitTab 拆分以守住单文件 ≤ 600 行，并对单文件 diff 筛选做 useMemo 缓存。

import { memo, useMemo } from "react";
import { DiffLines } from "../../components/DiffLines";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import { relAgo } from "../../state/format";
import { toast } from "../../state/store";
import type { GitCommitDetail as GitCommitDetailData } from "../../state/types";
import { copyText, insertToComposer } from "../../state/ui";
import { FilterInput } from "./FilterInput";
import { filterDiffByFile } from "./gitGraph";
import styles from "./GitTab.module.css";

export const GitDirtyDiffPane = memo(function GitDirtyDiffPane(props: {
  sessionId: string;
  title: string;
  path: string | null;
  diff: string;
  truncated: boolean;
  onClose: () => void;
}) {
  return (
    <div className={styles.root}>
      <div className={styles.header}>
        <IconButton title="返回" onClick={props.onClose}>
          <Icon name="back" size={14} />
        </IconButton>
        <span className={styles.detailTitle}>{props.title}</span>
        {props.path ? (
          <Button
            size="xs"
            onClick={() => {
              insertToComposer(props.sessionId, props.path!);
              toast(`已插入引用 ${props.path}`);
            }}
          >
            引用
          </Button>
        ) : null}
      </div>
      <div className={styles.detailBody}>
        {props.truncated ? <div className={styles.sectionLabel}>前 256 KB</div> : null}
        {props.diff ? (
          <DiffLines diff={props.diff} />
        ) : (
          <div className={styles.empty}>无文本差异</div>
        )}
      </div>
    </div>
  );
});

export const GitCommitDetailPane = memo(function GitCommitDetailPane(props: {
  detail: GitCommitDetailData;
  refs: readonly string[];
  now: number;
  detailFile: string | null;
  detailFileFilter: string;
  detailFileDiffs: Record<string, { diff: string; truncated: boolean }>;
  loadingFileDiff: boolean;
  detailFileErr: string | null;
  onClose: () => void;
  onSelectFile: (path: string | null) => void;
  onFileFilterChange: (value: string) => void;
}) {
  const {
    detail,
    refs,
    now,
    detailFile,
    detailFileFilter,
    detailFileDiffs,
    loadingFileDiff,
    detailFileErr,
  } = props;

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

  return (
    <div className={styles.root}>
      <div className={styles.header}>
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
      </div>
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
            <button
              key={f.path}
              type="button"
              className={
                detailFile === f.path ? `${styles.fileRow} ${styles.fileRowOn}` : styles.fileRow
              }
              onClick={() => props.onSelectFile(f.path)}
            >
              <span className={styles.fileStatus} data-st={f.status}>
                {f.status}
              </span>
              <span className={styles.filePath}>{f.path}</span>
              <span className={styles.fileStat}>
                +{f.additions} -{f.deletions}
              </span>
            </button>
          ))}
        </div>
        <div className={styles.sectionLabel}>Diff{shownTruncated ? "（前 256 KB）" : ""}</div>
        {useRemoteFile && loadingFileDiff && !remoteFile ? (
          <div className={styles.empty}>正在加载文件 Diff…</div>
        ) : useRemoteFile && detailFileErr && !remoteFile ? (
          <div className={styles.empty}>{detailFileErr}</div>
        ) : shownDiff === null ? (
          <div className={styles.empty}>未找到该文件的文本差异</div>
        ) : shownDiff ? (
          <DiffLines diff={shownDiff} />
        ) : (
          <div className={styles.empty}>无文本差异</div>
        )}
      </div>
    </div>
  );
});
