// Git 分支总改动折叠区（切出点至当前工作区全量净改动）：与未提交改动区共享极简平铺语言，支持随时切换对比基线。

import { memo } from "react";
import { FilterInput } from "../../components/FilterInput";
import { Icon } from "../../components/Icon";
import { SearchableSelect, type SelectGroup } from "../../components/SearchableSelect";
import { IconButton } from "../../components/controls";
import type { GitFileChange } from "../../state/types";
import { openWorkspaceFile } from "../../state/ui";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { gitStatusLabel, resolveGitTargetPath, sanitizeBidiDisplay } from "./filesTreeHelpers";
import styles from "./GitBranchDiffBox.module.css";
import detailStyles from "./GitCommitDetail.module.css";

function splitDisplayPath(path: string): { name: string; dir: string } {
  if (path.includes(" => ")) return { name: path, dir: "" };
  const slash = path.lastIndexOf("/");
  if (slash < 0) return { name: path, dir: "" };
  return { name: path.slice(slash + 1), dir: path.slice(0, slash) };
}

export const GitBranchDiffBox = memo(function GitBranchDiffBox(props: {
  sessionId: string;
  open: boolean;
  onToggleOpen: () => void;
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
  onRetry: () => void;
}) {
  const {
    sessionId,
    open,
    onToggleOpen,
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
  } = props;

  return (
    <div
      className={
        open ? detailStyles.dirtyBox : `${detailStyles.dirtyBox} ${detailStyles.dirtyBoxClosed}`
      }
      data-branch-diff-box=""
    >
      <div className={detailStyles.dirtyHead}>
        <div className={styles.headLeft}>
          <button
            type="button"
            className={detailStyles.dirtyToggle}
            aria-expanded={open}
            aria-label={baseRef ? `对比 ${baseRef}` : "分支对比"}
            onClick={onToggleOpen}
          >
            <Icon name={open ? "chevD" : "chevR"} size={12} className={detailStyles.dirtyChev} />
            <span>对比</span>
          </button>
          {baseRef && baseGroups.length > 0 ? (
            <div className={styles.baseSelect}>
              <SearchableSelect
                value={baseRef}
                groups={baseGroups}
                sheetTitle="选择对比基线"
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
        <IconButton
          size="sm"
          title={baseRef ? `对比 ${baseRef} 全部 Diff` : "全部 Diff"}
          aria-label="对比全部 Diff"
          disabled={!baseRef || totalCount === 0}
          onClick={() => props.onOpenDiff(null)}
        >
          <Icon name="diff" size={14} />
        </IconButton>
      </div>

      {open ? (
        loading && totalCount === 0 ? (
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
            <div className={detailStyles.fileList}>
              {files.map((f, i) => {
                const { name, dir } = splitDisplayPath(f.path);
                const safePath = sanitizeBidiDisplay(f.path);
                const safeName = sanitizeBidiDisplay(name);
                const safeDir = dir ? sanitizeBidiDisplay(dir) : "";
                const isSelected = selectedPath === f.path;
                return (
                  <div key={`${f.path}-${i}`} className={detailStyles.fileRowWrap}>
                    <button
                      type="button"
                      className={
                        isSelected
                          ? `${detailStyles.fileRow} ${detailStyles.fileRowOn}`
                          : detailStyles.fileRow
                      }
                      title={safePath}
                      onClick={() => props.onOpenDiff(f.path)}
                    >
                      <span
                        className={detailStyles.fileStatus}
                        data-st={f.status}
                        title={gitStatusLabel(f.status)}
                        aria-label={gitStatusLabel(f.status)}
                      >
                        {f.status}
                      </span>
                      <span className={detailStyles.fileNameWrap}>
                        <span className={detailStyles.fileName}>
                          <bdi>{safeName}</bdi>
                        </span>
                        {safeDir ? (
                          <span className={detailStyles.fileDir}>
                            <bdi>{safeDir}</bdi>
                          </span>
                        ) : null}
                      </span>
                      {f.additions > 0 || f.deletions > 0 ? (
                        <span className={detailStyles.fileStat}>
                          {f.additions > 0 ? (
                            <span className={detailStyles.statAdd}>+{f.additions}</span>
                          ) : null}
                          {f.deletions > 0 ? (
                            <span className={detailStyles.statDel}>-{f.deletions}</span>
                          ) : null}
                        </span>
                      ) : null}
                    </button>
                    {f.status !== "D" ? (
                      <span className={detailStyles.rowActions}>
                        <IconButton
                          size="sm"
                          title="在文件面板打开"
                          onClick={() =>
                            openWorkspaceFile(
                              sessionId,
                              repoPathToWorkspacePath(resolveGitTargetPath(f.path), repoPrefix),
                            )
                          }
                        >
                          <Icon name="external" size={12} />
                        </IconButton>
                      </span>
                    ) : null}
                  </div>
                );
              })}
            </div>
          </>
        )
      ) : null}
    </div>
  );
});
