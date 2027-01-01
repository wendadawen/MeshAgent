// Git 提交拓扑轨道、未提交/分支改动文件树盒子与就地展开的提交详情面板（差异详情视图见 GitDiffPanes.tsx）。

import { memo, useMemo, type ReactNode } from "react";
import { Icon } from "../../components/Icon";
import { SearchableSelect, type SelectGroup } from "../../components/SearchableSelect";
import { IconButton } from "../../components/controls";
import { relAgo } from "../../lib/format";
import type {
  GitCommitDetail as GitCommitDetailData,
  GitFileChange,
  GitStatusFile,
} from "../../state/types";
import { copyText } from "../../state/ui";
import {
  GitChangedFileTree,
  useGitTreeCollapse,
  type GitChangedFileItem,
} from "./GitChangedFileTree";
import { buildGitFileTree } from "./gitFileTree";
import type { GraphRow } from "./gitGraph";
import styles from "./GitCommitDetail.module.css";
import chrome from "./workspaceChrome.module.css";

const LANE_W = 12;
const RAIL_BASE_H = 34;
const RAIL_NODE_Y = 17;
const laneX = (lane: number) => 6 + lane * LANE_W;

function collectOutgoingLanes(edges: GraphRow["edges"]) {
  const seen = new Set<number>();
  const list: { lane: number; color: number }[] = [];
  for (const edge of edges) {
    if (edge.part !== "out" && edge.part !== "through") continue;
    if (seen.has(edge.to)) continue;
    seen.add(edge.to);
    list.push({ lane: edge.to, color: edge.color });
  }
  return list;
}

/** 提交拓扑轨道：绝对定位随行高延展，避免无 viewBox 的 SVG 触发 150px 固有高度撑大行高。 */
export const CommitRail = memo(function CommitRail({
  row,
  compact = false,
}: {
  row: GraphRow;
  compact?: boolean;
}) {
  const width = row.columns * LANE_W;
  const x = laneX(row.lane);
  const merge = row.commit.parents.length > 1;
  const baseH = compact ? 28 : RAIL_BASE_H;
  const nodeY = compact ? 14 : RAIL_NODE_Y;
  const bottomExtensions = useMemo(() => collectOutgoingLanes(row.edges), [row.edges]);

  return (
    <span className={styles.railSlot} aria-hidden="true">
      <svg className={styles.graphSvg} width={width}>
        {row.edges.map(({ from, to, color, part }, i) => {
          const a = laneX(from);
          const b = laneX(to);
          const start = part === "out" ? nodeY : 0;
          const end = part === "in" ? nodeY : baseH;
          const d =
            a === b
              ? `M${a} ${start}V${end}`
              : part === "in"
                ? `M${a} 0 Q${a} ${nodeY} ${b} ${nodeY}`
                : `M${a} ${nodeY} Q${b} ${nodeY} ${b} ${baseH}`;
          return <path key={i} d={d} data-track={color} />;
        })}
        {bottomExtensions.map(({ lane, color }) => {
          const bx = laneX(lane);
          return (
            <line key={`ext-${lane}`} x1={bx} y1={baseH} x2={bx} y2="100%" data-track={color} />
          );
        })}
        <g data-track={row.color}>
          <circle
            cx={x}
            cy={nodeY}
            r={merge ? (compact ? 4 : 4.5) : compact ? 3.5 : 4}
            className={merge ? styles.merge : styles.node}
          />
          {merge ? <circle cx={x} cy={nodeY} r={1.8} fill="currentColor" /> : null}
        </g>
      </svg>
      <svg className={styles.railSizer} width={width} height={1} />
    </span>
  );
});

/** 提交详情展开区的纵向续接泳道：与 CommitRail 的出线轨道对齐，消除展开详情时图谱竖线断层。 */
export const CommitContinuationRail = memo(function CommitContinuationRail({
  row,
}: {
  row: GraphRow;
}) {
  const width = row.columns * LANE_W;
  const lanes = useMemo(() => collectOutgoingLanes(row.edges), [row.edges]);

  return (
    <span className={styles.railSlot} aria-hidden="true">
      <svg className={styles.graphSvg} width={width}>
        {lanes.map(({ lane, color }) => {
          const bx = laneX(lane);
          return <line key={`cont-${lane}`} x1={bx} y1={0} x2={bx} y2="100%" data-track={color} />;
        })}
      </svg>
      <svg className={styles.railSizer} width={width} height={1} />
    </span>
  );
});

/** 共享 Git 目录树卡片壳（未提交改动与分支改动共用）：统一目录树构建、大列表自动折叠与顶栏按钮。 */
function GitFileTreeBox(props: {
  sessionId: string;
  collapseKey: string;
  items: readonly GitChangedFileItem[];
  totalCount: number;
  repoPrefix?: string;
  dataAttr: "dirty" | "branch";
  headLeft: ReactNode;
  allDiffTitle: string;
  allDiffLabel: string;
  allDiffDisabled?: boolean;
  onOpenAllDiff: () => void;
  fallbackBody?: ReactNode;
}) {
  const { sessionId, collapseKey, items, totalCount, repoPrefix } = props;
  const tree = useMemo(
    () =>
      buildGitFileTree(
        items,
        (item) => item.path,
        (item) => item.key,
      ),
    [items],
  );
  const { collapsed, toggleDir, hasDirs, allCollapsed, toggleAll } = useGitTreeCollapse(
    tree,
    totalCount,
    collapseKey,
  );

  return (
    <div
      className={styles.dirtyBox}
      data-dirty-files-box={props.dataAttr === "dirty" ? "" : undefined}
      data-branch-diff-box={props.dataAttr === "branch" ? "" : undefined}
    >
      <div className={styles.dirtyHead}>
        {props.headLeft}
        <div className={chrome.inlineActs}>
          {hasDirs ? (
            <IconButton
              size="sm"
              title={allCollapsed ? "展开全部目录" : "折叠全部目录"}
              aria-label={allCollapsed ? "展开全部目录" : "折叠全部目录"}
              onClick={toggleAll}
            >
              <Icon name="collapseAll" size={14} />
            </IconButton>
          ) : null}
          <IconButton
            size="sm"
            title={props.allDiffTitle}
            aria-label={props.allDiffLabel}
            disabled={props.allDiffDisabled}
            onClick={props.onOpenAllDiff}
          >
            <Icon name="diff" size={14} />
          </IconButton>
        </div>
      </div>
      {props.fallbackBody ?? (
        <GitChangedFileTree
          sessionId={sessionId}
          items={items}
          tree={tree}
          collapsed={collapsed}
          onToggleDir={toggleDir}
          repoPrefix={repoPrefix}
        />
      )}
    </div>
  );
}

/** 未提交改动文件列表视图：独享「改动」切页，按目录树分层展示并支持大列表自动收起与一键折叠/展开。 */
export const GitDirtyFilesBox = memo(function GitDirtyFilesBox(props: {
  sessionId: string;
  files: readonly GitStatusFile[];
  totalCount: number;
  repoPrefix?: string;
  selectedPath?: string | null;
  selectedStaged?: boolean;
  onOpenDiff: (file: GitStatusFile | null) => void;
}) {
  const { sessionId, files, totalCount, repoPrefix, selectedPath, selectedStaged, onOpenDiff } =
    props;

  const treeItems = useMemo<GitChangedFileItem[]>(
    () =>
      files.map((f, i) => ({
        key: `${f.path}-${f.staged ? "s" : "u"}-${i}`,
        path: f.path,
        status: f.status,
        staged: f.staged,
        selected:
          selectedPath !== null &&
          selectedPath !== undefined &&
          selectedPath === f.path &&
          Boolean(selectedStaged) === Boolean(f.staged),
        onSelect: () => onOpenDiff(f),
      })),
    [files, selectedPath, selectedStaged, onOpenDiff],
  );

  return (
    <GitFileTreeBox
      sessionId={sessionId}
      collapseKey={sessionId}
      items={treeItems}
      totalCount={totalCount}
      repoPrefix={repoPrefix}
      dataAttr="dirty"
      headLeft={
        <div className={styles.dirtyTitle}>
          <span>未提交改动</span>
          <span className={styles.dirtyCount}>{totalCount}</span>
        </div>
      }
      allDiffTitle="全部 Diff"
      allDiffLabel="全部 Diff"
      onOpenAllDiff={() => onOpenDiff(null)}
    />
  );
});

/** Git 分支总改动面板（切出点至当前工作区全量净改动）：独享「分支」切页。 */
export const GitBranchDiffBox = memo(function GitBranchDiffBox(props: {
  sessionId: string;
  baseRef: string | null;
  baseGroups: SelectGroup[];
  onSelectBase: (base: string) => void;
  files: readonly GitFileChange[];
  totalCount: number;
  truncated?: boolean;
  totals: { additions: number; deletions: number };
  repoPrefix?: string;
  selectedPath?: string | null;
  loading: boolean;
  error: string | null;
  onOpenDiff: (path: string | null) => void;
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

  const fallbackBody =
    loading && totalCount === 0 ? (
      <div className={styles.emptyFiles}>正在计算…</div>
    ) : error ? (
      <div className={styles.errRow}>
        <span>{error}</span>
        <button type="button" className={styles.retryBtn} onClick={props.onRetry}>
          重试
        </button>
      </div>
    ) : totalCount === 0 ? (
      <div className={styles.emptyFiles}>暂无改动</div>
    ) : undefined;

  return (
    <GitFileTreeBox
      sessionId={sessionId}
      collapseKey={`${sessionId}:${baseRef ?? ""}`}
      items={treeItems}
      totalCount={totalCount}
      repoPrefix={repoPrefix}
      dataAttr="branch"
      headLeft={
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
          {props.truncated ? <span>部分统计</span> : null}
          {!loading && !props.truncated && (totals.additions > 0 || totals.deletions > 0) ? (
            <span className={styles.stats}>
              {totals.additions > 0 ? (
                <span className={styles.statAdd}>+{totals.additions}</span>
              ) : null}
              {totals.deletions > 0 ? (
                <span className={styles.statDel}>-{totals.deletions}</span>
              ) : null}
            </span>
          ) : null}
        </div>
      }
      allDiffTitle={baseRef ? `相对 ${baseRef} 全部 Diff` : "全部 Diff"}
      allDiffLabel="查看分支全部 Diff"
      allDiffDisabled={!baseRef || totalCount === 0}
      onOpenAllDiff={() => onOpenDiff(null)}
      fallbackBody={fallbackBody}
    />
  );
});

/** 仿 VSCode 提交节点展开区：先展示完整提交说明、变更文件总数与逐文件清单，点选文件后再按需看 Diff。 */
export const GitCommitFilesPanel = memo(function GitCommitFilesPanel(props: {
  sessionId: string;
  detail: GitCommitDetailData;
  repoPrefix?: string;
  now: number;
  selectedFile?: string | null;
  standalone?: boolean;
  compact?: boolean;
  rowSubject?: string;
  onSelectFile: (path: string) => void;
  onClose?: () => void;
}) {
  const {
    sessionId,
    detail,
    repoPrefix,
    now,
    selectedFile,
    standalone,
    compact = false,
    rowSubject,
  } = props;
  const extraMessage = useMemo(() => {
    const full = detail.message.trim();
    if (!full) return "";
    if (standalone || !rowSubject) return full;
    const head = rowSubject.trim();
    if (full === head) return "";
    if (full.startsWith(head)) return full.slice(head.length).trim();
    return full;
  }, [detail.message, rowSubject, standalone]);

  const totals = useMemo(() => {
    let additions = 0;
    let deletions = 0;
    for (const f of detail.files) {
      additions += f.additions;
      deletions += f.deletions;
    }
    return { additions, deletions };
  }, [detail.files]);

  const { onSelectFile } = props;
  const commitTreeItems = useMemo<GitChangedFileItem[]>(
    () =>
      detail.files.map((f) => ({
        key: f.path,
        path: f.path,
        status: f.status,
        additions: f.additions,
        deletions: f.deletions,
        selected: selectedFile === f.path,
        onSelect: () => onSelectFile(f.path),
      })),
    [detail.files, selectedFile, onSelectFile],
  );

  return (
    <div
      className={
        standalone ? `${styles.expandedPanel} ${styles.standalonePanel}` : styles.expandedPanel
      }
      data-commit-files={detail.sha}
    >
      <div className={styles.expandedHead}>
        <button
          type="button"
          className={styles.detailSha}
          title="复制完整 SHA"
          onClick={() => copyText(detail.sha, "已复制 SHA")}
        >
          {detail.sha.slice(0, 8)}
        </button>
        <span className={styles.expandedAuthor}>
          {detail.author} · {relAgo(detail.timestamp, now)}
        </span>
        {compact && !standalone && (totals.additions > 0 || totals.deletions > 0) ? (
          <span className={styles.totalStats}>
            {totals.additions > 0 ? (
              <span className={styles.statAdd}>+{totals.additions}</span>
            ) : null}
            {totals.deletions > 0 ? (
              <span className={styles.statDel}>-{totals.deletions}</span>
            ) : null}
          </span>
        ) : null}
        {standalone && props.onClose ? (
          <IconButton size="sm" title="收起提交" onClick={props.onClose}>
            <Icon name="x" size={12} />
          </IconButton>
        ) : null}
      </div>

      {extraMessage ? <div className={styles.detailMsg}>{extraMessage}</div> : null}

      {!compact || standalone ? (
        <div className={styles.sectionLabel}>
          <span>
            {detail.truncated ? "部分改动" : "修改了"} {detail.files.length} 个文件
          </span>
          {totals.additions > 0 || totals.deletions > 0 ? (
            <span className={styles.totalStats}>
              {totals.additions > 0 ? (
                <span className={styles.statAdd}>+{totals.additions}</span>
              ) : null}
              {totals.deletions > 0 ? (
                <span className={styles.statDel}>-{totals.deletions}</span>
              ) : null}
            </span>
          ) : null}
        </div>
      ) : null}

      {detail.files.length === 0 ? (
        <div className={styles.emptyFiles}>本次提交无文件变更</div>
      ) : (
        <GitChangedFileTree sessionId={sessionId} items={commitTreeItems} repoPrefix={repoPrefix} />
      )}
    </div>
  );
});
