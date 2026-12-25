// Git 提交变更文件面板（VSCode 风格就地展开）与单文件 / 未提交差异视图：支持选行引用、批量批注回流与一键跳原文件预览。

import { memo, useCallback, useEffect, useMemo, useState } from "react";
import { DiffLines, type DiffLineClickInfo } from "../../components/DiffLines";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import { relAgo } from "../../state/format";
import { nextLineSelection, type LineSelection } from "../../state/reviewAnnotations";
import { toast } from "../../state/store";
import type { GitCommitDetail as GitCommitDetailData, GitStatusFile } from "../../state/types";
import { copyText, insertToComposer, openWorkspaceDir, openWorkspaceFile } from "../../state/ui";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { formatFileMention, gitStatusLabel } from "./filesTreeHelpers";
import { FilterInput } from "./FilterInput";
import { PathBreadcrumbs } from "./PathBreadcrumbs";
import { ReviewBatchDock, ReviewSelectionBar } from "./ReviewQuoteBar";
import type { GraphRow } from "./gitGraph";
import styles from "./GitTab.module.css";
import chrome from "./workspaceChrome.module.css";

const LANE_W = 12;
const RAIL_BASE_H = 34;
const RAIL_NODE_Y = 17;
const laneX = (lane: number) => 6 + lane * LANE_W;

/** 提交拓扑轨道：绝对定位随行高延展，避免无 viewBox 的 SVG 触发 150px 固有高度撑大行高。 */
export const CommitRail = memo(function CommitRail({ row }: { row: GraphRow }) {
  const width = row.columns * LANE_W;
  const x = laneX(row.lane);
  const merge = row.commit.parents.length > 1;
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
          const start = part === "out" ? RAIL_NODE_Y : 0;
          const end = part === "in" ? RAIL_NODE_Y : RAIL_BASE_H;
          const d =
            a === b
              ? `M${a} ${start}V${end}`
              : part === "in"
                ? `M${a} 0 Q${a} ${RAIL_NODE_Y} ${b} ${RAIL_NODE_Y}`
                : `M${a} ${RAIL_NODE_Y} Q${b} ${RAIL_NODE_Y} ${b} ${RAIL_BASE_H}`;
          return <path key={i} d={d} data-track={color} />;
        })}
        {bottomExtensions.map(({ lane, color }) => {
          const bx = laneX(lane);
          return (
            <line
              key={`ext-${lane}`}
              x1={bx}
              y1={RAIL_BASE_H}
              x2={bx}
              y2="100%"
              data-track={color}
            />
          );
        })}
        <g data-track={row.color}>
          <circle
            cx={x}
            cy={RAIL_NODE_Y}
            r={merge ? 4.5 : 4}
            className={merge ? styles.merge : styles.node}
          />
          {merge ? <circle cx={x} cy={RAIL_NODE_Y} r={1.9} fill="currentColor" /> : null}
        </g>
      </svg>
      <svg className={styles.railSizer} width={width} height={1} />
    </span>
  );
});

/** 拆分文件路径为文件名与所在目录（仿 VSCode 变更文件行：文件名清晰加粗、目录路径置灰）。 */
export function splitDisplayPath(path: string): { name: string; dir: string } {
  if (path.includes(" => ")) return { name: path, dir: "" };
  const slash = path.lastIndexOf("/");
  if (slash < 0) return { name: path, dir: "" };
  return { name: path.slice(slash + 1), dir: path.slice(0, slash) };
}

/** 未提交改动文件列表卡片（与提交文件列表共享 VSCode 文件名/目录拆分视觉）。 */
export const GitDirtyFilesBox = memo(function GitDirtyFilesBox(props: {
  sessionId: string;
  files: readonly GitStatusFile[];
  totalCount: number;
  repoPrefix?: string;
  filter: string;
  onFilterChange: (value: string) => void;
  onOpenDiff: (file: GitStatusFile | null) => void;
}) {
  const { sessionId, files, totalCount, repoPrefix, filter } = props;
  return (
    <div className={styles.dirtyBox}>
      <div className={styles.dirtyHead}>
        <span>未提交改动 ({totalCount})</span>
        <Button size="xs" onClick={() => props.onOpenDiff(null)}>
          全部 Diff
        </Button>
      </div>
      {totalCount >= 6 ? (
        <FilterInput
          variant="compact"
          className={styles.inlineFilter}
          value={filter}
          placeholder="筛选未提交文件…"
          clearLabel="清空未提交文件筛选"
          onChange={props.onFilterChange}
        />
      ) : null}
      {files.map((f, i) => {
        const { name, dir } = splitDisplayPath(f.path);
        return (
          <div key={`${f.path}-${f.staged ? "s" : "u"}-${i}`} className={styles.fileRowWrap}>
            <button
              type="button"
              className={styles.fileRow}
              title={f.path}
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
                <span className={styles.fileName}>{name}</span>
                {dir ? <span className={styles.fileDir}>{dir}</span> : null}
              </span>
              {f.staged ? <Tag accent>暂存</Tag> : null}
            </button>
            <IconButton
              size="sm"
              title="在文件面板打开"
              onClick={() =>
                openWorkspaceFile(sessionId, repoPathToWorkspacePath(f.path, repoPrefix))
              }
            >
              <Icon name="external" size={12} />
            </IconButton>
          </div>
        );
      })}
    </div>
  );
});

export const GitDirtyDiffPane = memo(function GitDirtyDiffPane(props: {
  sessionId: string;
  title: string;
  path: string | null;
  staged?: boolean;
  repoPrefix?: string;
  diff: string;
  truncated: boolean;
  onClose: () => void;
}) {
  const { sessionId, path, staged, repoPrefix, diff, truncated } = props;
  const [selection, setSelection] = useState<{ range: LineSelection; rawPath: string } | null>(
    null,
  );

  useEffect(() => {
    setSelection(null);
  }, [path, diff]);

  const handleLineClick = useCallback(
    (info: DiffLineClickInfo) => {
      const wsPath = repoPathToWorkspacePath(info.filePath, repoPrefix);
      setSelection((prev) => {
        const next = nextLineSelection(prev?.range ?? null, wsPath, info.line, info.shiftKey);
        return next ? { range: next, rawPath: info.filePath } : null;
      });
    },
    [repoPrefix],
  );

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
        <PathBreadcrumbs
          path={props.title}
          onSelectDir={
            path && props.title === path && !repoPrefix
              ? (dir) => openWorkspaceDir(sessionId, dir)
              : undefined
          }
        />
        {staged ? <Tag accent>已暂存</Tag> : null}
        {path ? (
          <>
            <Button size="xs" onClick={() => handleOpenFile(path)}>
              打开文件
            </Button>
            <Button
              size="xs"
              onClick={() => {
                const mention = formatFileMention(repoPathToWorkspacePath(path, repoPrefix));
                insertToComposer(sessionId, mention);
                toast(`已插入引用 ${mention}`, "check");
              }}
            >
              引用
            </Button>
          </>
        ) : null}
      </div>
      {selection ? (
        <ReviewSelectionBar
          sessionId={sessionId}
          selection={selection.range}
          onClear={() => setSelection(null)}
        />
      ) : null}
      <div className={styles.detailBody}>
        {truncated ? <div className={styles.sectionLabel}>前 256 KB</div> : null}
        {diff ? (
          <DiffLines
            diff={diff}
            filePath={path ?? ""}
            selectable
            selectedRange={
              selection
                ? {
                    filePath: selection.rawPath,
                    startLine: selection.range.startLine,
                    endLine: selection.range.endLine,
                  }
                : null
            }
            onLineClick={handleLineClick}
            onOpenFile={handleOpenFile}
          />
        ) : (
          <div className={chrome.paneEmpty}>无文本差异</div>
        )}
      </div>
      <ReviewBatchDock sessionId={sessionId} />
    </div>
  );
});

/** 仿 VSCode 提交节点展开区：先展示完整提交说明、变更文件总数与逐文件清单，点选文件后再按需看 Diff。 */
export const GitCommitFilesPanel = memo(function GitCommitFilesPanel(props: {
  sessionId: string;
  detail: GitCommitDetailData;
  repoPrefix?: string;
  refs: readonly string[];
  now: number;
  selectedFile?: string | null;
  filter: string;
  standalone?: boolean;
  rowSubject?: string;
  onFilterChange: (value: string) => void;
  onSelectFile: (path: string) => void;
  onClose?: () => void;
}) {
  const { sessionId, detail, repoPrefix, refs, now, selectedFile, filter, standalone, rowSubject } =
    props;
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
      openWorkspaceFile(sessionId, repoPathToWorkspacePath(targetPath, repoPrefix)),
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
        {standalone && props.onClose ? (
          <IconButton size="sm" title="收起提交" onClick={props.onClose}>
            <Icon name="x" size={12} />
          </IconButton>
        ) : null}
      </div>

      {extraMessage ? <div className={styles.detailMsg}>{extraMessage}</div> : null}

      {refs.length > 0 ? (
        <div className={styles.refRow}>
          {refs.map((ref) => (
            <span key={ref} className={styles.refPill} title={ref}>
              <Icon name="branch" size={11} />
              <span>{ref}</span>
            </span>
          ))}
        </div>
      ) : null}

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
            return (
              <div key={f.path} className={styles.fileRowWrap}>
                <button
                  type="button"
                  className={
                    selectedFile === f.path
                      ? `${styles.fileRow} ${styles.fileRowOn}`
                      : styles.fileRow
                  }
                  title={f.path}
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
                    <span className={styles.fileName}>{name}</span>
                    {dir ? <span className={styles.fileDir}>{dir}</span> : null}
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
                <IconButton size="sm" title="在文件面板打开" onClick={() => handleOpenFile(f.path)}>
                  <Icon name="external" size={12} />
                </IconButton>
                <IconButton
                  size="sm"
                  title="引用文件路径"
                  onClick={() => {
                    const mention = formatFileMention(repoPathToWorkspacePath(f.path, repoPrefix));
                    insertToComposer(sessionId, mention);
                    toast(`已插入引用 ${mention}`, "check");
                  }}
                >
                  <Icon name="inter" size={12} />
                </IconButton>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
});

/** 单个提交文件的差异详情页：按需加载单文件 Diff，支持选行批注、跳转原文件与返回已展开的提交列表。 */
export const GitCommitDetailPane = memo(function GitCommitDetailPane(props: {
  sessionId: string;
  sha: string;
  filePath: string;
  repoPrefix?: string;
  diff: string | null;
  truncated: boolean;
  loading: boolean;
  error: string | null;
  onClose: () => void;
  onRetry?: () => void;
}) {
  const { sessionId, sha, filePath, repoPrefix, diff, truncated, loading, error } = props;
  const [selection, setSelection] = useState<{ range: LineSelection; rawPath: string } | null>(
    null,
  );

  useEffect(() => {
    setSelection(null);
  }, [sha, filePath, diff]);

  const handleLineClick = useCallback(
    (info: DiffLineClickInfo) => {
      const wsPath = repoPathToWorkspacePath(info.filePath, repoPrefix);
      setSelection((prev) => {
        const next = nextLineSelection(prev?.range ?? null, wsPath, info.line, info.shiftKey);
        return next ? { range: next, rawPath: info.filePath } : null;
      });
    },
    [repoPrefix],
  );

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
        <PathBreadcrumbs
          path={filePath}
          onSelectDir={!repoPrefix ? (dir) => openWorkspaceDir(sessionId, dir) : undefined}
        />
        <button
          type="button"
          className={styles.detailSha}
          title="复制完整 SHA"
          onClick={() => copyText(sha, "已复制 SHA")}
        >
          {sha.slice(0, 8)}
        </button>
        <Button size="xs" onClick={() => handleOpenFile(filePath)}>
          打开文件
        </Button>
        <Button
          size="xs"
          onClick={() => {
            const mention = formatFileMention(repoPathToWorkspacePath(filePath, repoPrefix));
            insertToComposer(sessionId, mention);
            toast(`已插入引用 ${mention}`, "check");
          }}
        >
          引用
        </Button>
      </div>
      {selection ? (
        <ReviewSelectionBar
          sessionId={sessionId}
          selection={selection.range}
          onClear={() => setSelection(null)}
        />
      ) : null}
      <div className={styles.detailBody}>
        {truncated ? <div className={styles.sectionLabel}>Diff（前 256 KB）</div> : null}
        {loading && diff === null ? (
          <div className={chrome.paneEmpty}>正在加载文件 Diff…</div>
        ) : error && diff === null ? (
          <div className={chrome.paneEmpty}>
            <span>{error}</span>
            {props.onRetry ? (
              <Button size="xs" onClick={props.onRetry}>
                重试
              </Button>
            ) : null}
          </div>
        ) : diff === null ? (
          <div className={chrome.paneEmpty}>未找到该文件的文本差异</div>
        ) : diff ? (
          <DiffLines
            diff={diff}
            filePath={filePath}
            selectable
            selectedRange={
              selection
                ? {
                    filePath: selection.rawPath,
                    startLine: selection.range.startLine,
                    endLine: selection.range.endLine,
                  }
                : null
            }
            onLineClick={handleLineClick}
            onOpenFile={handleOpenFile}
          />
        ) : (
          <div className={chrome.paneEmpty}>无文本差异</div>
        )}
      </div>
      <ReviewBatchDock sessionId={sessionId} />
    </div>
  );
});
