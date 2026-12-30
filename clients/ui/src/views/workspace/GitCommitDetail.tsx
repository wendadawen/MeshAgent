// Git 提交拓扑轨道、未提交文件卡与就地展开的变更文件面板（差异详情视图见 GitDiffPanes.tsx）。

import { memo, useCallback, useMemo } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, Tag } from "../../components/controls";
import { relAgo } from "../../lib/format";
import type { GitCommitDetail as GitCommitDetailData, GitStatusFile } from "../../state/types";
import { copyText, openWorkspaceFile } from "../../state/ui";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { gitStatusLabel, resolveGitTargetPath, sanitizeBidiDisplay } from "./filesTreeHelpers";
import { FilterInput } from "../../components/FilterInput";
import type { GraphRow } from "./gitGraph";
import styles from "./GitCommitDetail.module.css";

const LANE_W = 12;
const RAIL_BASE_H = 34;
const RAIL_NODE_Y = 17;
const laneX = (lane: number) => 6 + lane * LANE_W;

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
  const bottomExtensions = useMemo(() => {
    const seen = new Set<number>();
    const list: { lane: number; color: number }[] = [];
    for (const edge of row.edges) {
      if (edge.part !== "out" && edge.part !== "through") continue;
      if (seen.has(edge.to)) continue;
      seen.add(edge.to);
      list.push({ lane: edge.to, color: edge.color });
    }
    return list;
  }, [row.edges]);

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
  const lanes = useMemo(() => {
    const seen = new Set<number>();
    const list: { lane: number; color: number }[] = [];
    for (const edge of row.edges) {
      if (edge.part !== "out" && edge.part !== "through") continue;
      if (seen.has(edge.to)) continue;
      seen.add(edge.to);
      list.push({ lane: edge.to, color: edge.color });
    }
    return list;
  }, [row.edges]);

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

/** 拆分文件路径为文件名与所在目录（仿 VSCode 变更文件行：文件名清晰加粗、目录路径置灰）。 */
function splitDisplayPath(path: string): { name: string; dir: string } {
  if (path.includes(" => ")) return { name: path, dir: "" };
  const slash = path.lastIndexOf("/");
  if (slash < 0) return { name: path, dir: "" };
  return { name: path.slice(slash + 1), dir: path.slice(0, slash) };
}

/** 未提交改动文件列表卡片（自带折叠头与全部 Diff 图标入口，零冗余重复栏位）。 */
export const GitDirtyFilesBox = memo(function GitDirtyFilesBox(props: {
  sessionId: string;
  open: boolean;
  onToggleOpen: () => void;
  files: readonly GitStatusFile[];
  totalCount: number;
  repoPrefix?: string;
  selectedPath?: string | null;
  selectedStaged?: boolean;
  filter: string;
  onFilterChange: (value: string) => void;
  onOpenDiff: (file: GitStatusFile | null) => void;
}) {
  const {
    sessionId,
    open,
    onToggleOpen,
    files,
    totalCount,
    repoPrefix,
    selectedPath,
    selectedStaged,
    filter,
  } = props;
  return (
    <div className={open ? styles.dirtyBox : `${styles.dirtyBox} ${styles.dirtyBoxClosed}`}>
      <div className={styles.dirtyHead}>
        <button
          type="button"
          className={styles.dirtyToggle}
          aria-expanded={open}
          onClick={onToggleOpen}
        >
          <Icon name={open ? "chevD" : "chevR"} size={12} className={styles.dirtyChev} />
          <span className={styles.dirtyDot} aria-hidden="true" />
          <span>改动</span>
          <span className={styles.dirtyCount}>{totalCount}</span>
        </button>
        <IconButton
          size="sm"
          title="全部 Diff"
          aria-label="全部 Diff"
          onClick={() => props.onOpenDiff(null)}
        >
          <Icon name="diff" size={14} />
        </IconButton>
      </div>
      {open && totalCount >= 6 ? (
        <FilterInput
          variant="compact"
          className={styles.inlineFilter}
          value={filter}
          placeholder="筛选文件"
          clearLabel="清空筛选"
          onChange={props.onFilterChange}
        />
      ) : null}
      {open ? (
        <div className={styles.fileList}>
          {files.map((f, i) => {
            const { name, dir } = splitDisplayPath(f.path);
            const safePath = sanitizeBidiDisplay(f.path);
            const safeName = sanitizeBidiDisplay(name);
            const safeDir = dir ? sanitizeBidiDisplay(dir) : "";
            const isSelected =
              selectedPath !== null &&
              selectedPath !== undefined &&
              selectedPath === f.path &&
              Boolean(selectedStaged) === Boolean(f.staged);
            return (
              <div key={`${f.path}-${f.staged ? "s" : "u"}-${i}`} className={styles.fileRowWrap}>
                <button
                  type="button"
                  className={isSelected ? `${styles.fileRow} ${styles.fileRowOn}` : styles.fileRow}
                  title={safePath}
                  onClick={() => props.onOpenDiff(f)}
                >
                  <span
                    className={styles.fileStatus}
                    data-st={f.status}
                    title={gitStatusLabel(f.status, f.staged)}
                    aria-label={gitStatusLabel(f.status, f.staged)}
                  >
                    {f.status}
                  </span>
                  <span className={styles.fileNameWrap}>
                    <span className={styles.fileName}>
                      <bdi>{safeName}</bdi>
                    </span>
                    {safeDir ? (
                      <span className={styles.fileDir}>
                        <bdi>{safeDir}</bdi>
                      </span>
                    ) : null}
                  </span>
                  {f.staged ? <Tag accent>暂存</Tag> : null}
                </button>
                <span className={styles.rowActions}>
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
              </div>
            );
          })}
        </div>
      ) : null}
    </div>
  );
});

/** 仿 VSCode 提交节点展开区：先展示完整提交说明、变更文件总数与逐文件清单，点选文件后再按需看 Diff。 */
export const GitCommitFilesPanel = memo(function GitCommitFilesPanel(props: {
  sessionId: string;
  detail: GitCommitDetailData;
  repoPrefix?: string;
  now: number;
  selectedFile?: string | null;
  filter: string;
  standalone?: boolean;
  compact?: boolean;
  rowSubject?: string;
  onFilterChange: (value: string) => void;
  onSelectFile: (path: string) => void;
  onClose?: () => void;
}) {
  const {
    sessionId,
    detail,
    repoPrefix,
    now,
    selectedFile,
    filter,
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
  const keyword = filter.trim().toLowerCase();
  const visibleFiles = useMemo(() => {
    if (!keyword) return detail.files;
    return detail.files.filter((f) => f.path.toLowerCase().includes(keyword));
  }, [detail.files, keyword]);

  const totals = useMemo(() => {
    let additions = 0;
    let deletions = 0;
    for (const f of detail.files) {
      additions += f.additions;
      deletions += f.deletions;
    }
    return { additions, deletions };
  }, [detail.files]);

  const handleOpenFile = useCallback(
    (targetPath: string) =>
      openWorkspaceFile(
        sessionId,
        repoPathToWorkspacePath(resolveGitTargetPath(targetPath), repoPrefix),
      ),
    [sessionId, repoPrefix],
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
          <span>修改了 {detail.files.length} 个文件</span>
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

      {detail.files.length >= 6 ? (
        <FilterInput
          variant="compact"
          className={styles.inlineFilter}
          value={filter}
          placeholder="筛选变更文件…"
          clearLabel="清空文件筛选"
          onChange={props.onFilterChange}
        />
      ) : null}

      {detail.files.length === 0 ? (
        <div className={styles.emptyFiles}>本次提交无文件变更</div>
      ) : visibleFiles.length === 0 ? (
        <div className={styles.emptyFiles}>无匹配的变更文件</div>
      ) : (
        <div className={styles.fileList}>
          {visibleFiles.map((f) => {
            const { name, dir } = splitDisplayPath(f.path);
            const safePath = sanitizeBidiDisplay(f.path);
            const safeName = sanitizeBidiDisplay(name);
            const safeDir = dir ? sanitizeBidiDisplay(dir) : "";
            return (
              <div key={f.path} className={styles.fileRowWrap}>
                <button
                  type="button"
                  className={
                    selectedFile === f.path
                      ? `${styles.fileRow} ${styles.fileRowOn}`
                      : styles.fileRow
                  }
                  title={safePath}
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
                  <span className={styles.fileNameWrap}>
                    <span className={styles.fileName}>
                      <bdi>{safeName}</bdi>
                    </span>
                    {safeDir ? (
                      <span className={styles.fileDir}>
                        <bdi>{safeDir}</bdi>
                      </span>
                    ) : null}
                  </span>
                  <span className={styles.fileStat}>
                    {f.additions > 0 ? (
                      <span className={styles.statAdd}>+{f.additions}</span>
                    ) : null}
                    {f.deletions > 0 ? (
                      <span className={styles.statDel}>-{f.deletions}</span>
                    ) : null}
                  </span>
                </button>
                <span className={styles.rowActions}>
                  <IconButton
                    size="sm"
                    title="在文件面板打开"
                    onClick={() => handleOpenFile(f.path)}
                  >
                    <Icon name="external" size={12} />
                  </IconButton>
                </span>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
});
