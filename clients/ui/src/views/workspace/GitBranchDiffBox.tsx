// Git 分支总改动面板（切出点至当前工作区全量净改动）：由顶栏图标按需展开，按目录树分层展示变更文件。

import { memo, useMemo } from "react";
import { FilterInput } from "../../components/FilterInput";
import { Icon } from "../../components/Icon";
import { SearchableSelect, type SelectGroup } from "../../components/SearchableSelect";
import { IconButton } from "../../components/controls";
import type { GitFileChange } from "../../state/types";
import { GitChangedFileTree, type GitChangedFileItem } from "./GitChangedFileTree";
import styles from "./GitBranchDiffBox.module.css";
import detailStyles from "./GitCommitDetail.module.css";

export const GitBranchDiffBox = memo(function GitBranchDiffBox(props: {
  sessionId: string;
  baseRef: string | null;
  baseGroups: SelectGroup[];
  onSelectBase: (base: string) => void;
  files: readonly GitFileChange[];
  totalCount: number;
  totals: { additions: number; deletions: number };
  repoPrefix?: string;
  selectedPath?: string | null;
  loading: boolean;
  error: string | null;
  filter: string;
  onFilterChange: (value: string) => void;
  onOpenDiff: (path: string | null) => void;
  onClose: () => void;
  onRetry: () => void;
}) {
  const {
    sessionId,
    baseRef,
    baseGroups,
    onSelectBase,
    files,
    totalCount,
    totals,
    repoPrefix,
    selectedPath,
    loading,
    error,
    filter,
    onOpenDiff,
  } = props;

  const treeItems = useMemo<GitChangedFileItem[]>(
    () =>
      files.map((f, i) => ({
        key: `${f.path}-${i}`,
        path: f.path,
        status: f.status,
        additions: f.additions,
        deletions: f.deletions,
        selected: selectedPath === f.path,
        canOpenFile: f.status !== "D",
        onSelect: () => onOpenDiff(f.path),
      })),
    [files, selectedPath, onOpenDiff],
  );

  return (
    <div className={detailStyles.dirtyBox} data-branch-diff-box="">
      <div className={detailStyles.dirtyHead}>
        <div className={styles.headLeft}>
          <span className={styles.baseArrow} aria-hidden="true">
            ←
          </span>
          {baseRef && baseGroups.length > 0 ? (
            <div className={styles.baseSelect}>
              <SearchableSelect
                value={baseRef}
                groups={baseGroups}
                title={baseRef ? `基准分支：${baseRef}` : "选择基准分支"}
                sheetTitle="选择基准分支"
                wide
                wrapOptions
                searchPlaceholder="搜索分支…"
                emptyText="没有匹配的分支"
                onChange={onSelectBase}
              />
            </div>
          ) : null}
          {!loading && totalCount > 0 ? (
            <span className={styles.stats}>
              <span className={styles.count}>{totalCount}</span>
              {totals.additions > 0 ? (
                <span className={detailStyles.statAdd}>+{totals.additions}</span>
              ) : null}
              {totals.deletions > 0 ? (
                <span className={detailStyles.statDel}>-{totals.deletions}</span>
              ) : null}
            </span>
          ) : null}
        </div>
        <div className={styles.headActions}>
          <IconButton
            size="sm"
            title={baseRef ? `相对 ${baseRef} 全部 Diff` : "全部 Diff"}
            aria-label="查看分支全部 Diff"
            disabled={!baseRef || totalCount === 0}
            onClick={() => onOpenDiff(null)}
          >
            <Icon name="diff" size={14} />
          </IconButton>
          <IconButton size="sm" title="收起" aria-label="收起分支改动" onClick={props.onClose}>
            <Icon name="x" size={12} />
          </IconButton>
        </div>
      </div>

      {loading && totalCount === 0 ? (
        <div className={detailStyles.emptyFiles}>正在计算…</div>
      ) : error ? (
        <div className={styles.errRow}>
          <span>{error}</span>
          <button type="button" className={styles.retryBtn} onClick={props.onRetry}>
            重试
          </button>
        </div>
      ) : totalCount === 0 ? (
        <div className={detailStyles.emptyFiles}>暂无改动</div>
      ) : (
        <>
          {totalCount >= 6 ? (
            <FilterInput
              variant="compact"
              className={detailStyles.inlineFilter}
              value={filter}
              placeholder="筛选文件"
              clearLabel="清空筛选"
              onChange={props.onFilterChange}
            />
          ) : null}
          <GitChangedFileTree sessionId={sessionId} items={treeItems} repoPrefix={repoPrefix} />
        </>
      )}
    </div>
  );
});
