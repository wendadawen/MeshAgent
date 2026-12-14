// 工作区「Git」标签页（只读增强）：本地/远程分支筛选、未提交改动直看 Diff、提交搜索、拓扑提交图与按文件查看单次提交 Diff。

import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { DiffLines } from "../../components/DiffLines";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import { SearchableSelect } from "../../components/SearchableSelect";
import { registerBackHandler } from "../../state/back";
import { reportError } from "../../state/errors";
import { relAgo } from "../../state/format";
import type { GitCommitDetail, GitStatusFile, Session } from "../../state/types";
import { copyText, insertToComposer } from "../../state/ui";
import {
  loadGitCommit,
  loadGitDiff,
  loadGitGraph,
  type GitGraphResult,
} from "../../state/workspace";
import { toast, useMesh } from "../../state/store";
import { useNow } from "../hooks";
import { FilterInput } from "./FilterInput";
import { filterDiffByFile, layoutGitGraph, type GraphRow } from "./gitGraph";
export { filterDiffByFile };
import styles from "./GitTab.module.css";

// 连线用行高归一化坐标，节点用外层画布的实际半径。触屏行增高时圆点不会变成椭圆。
const laneX = (lane: number) => 6 + lane * 12;

const CommitRail = memo(function CommitRail({ row }: { row: GraphRow }) {
  const width = row.columns * 12;
  const x = laneX(row.lane);
  const merge = row.commit.parents.length > 1;
  return (
    <svg className={styles.graphSvg} width={width} height="100%" aria-hidden="true">
      <svg viewBox={`0 0 ${width} 24`} preserveAspectRatio="none">
        {row.edges.map(({ from, to, color, part }, i) => {
          const a = laneX(from);
          const b = laneX(to);
          const start = part === "out" ? 12 : 0;
          const end = part === "in" ? 12 : 24;
          const d =
            a === b
              ? `M${a} ${start}V${end}`
              : part === "in"
                ? `M${a} 0 Q${a} 12 ${b} 12`
                : `M${a} 12 Q${b} 12 ${b} 24`;
          return <path key={i} d={d} data-track={color} vectorEffect="non-scaling-stroke" />;
        })}
      </svg>
      <g data-track={row.color}>
        <circle
          cx={x}
          cy="50%"
          r={merge ? 4.5 : 4}
          className={merge ? styles.merge : styles.node}
        />
        {merge ? <circle cx={x} cy="50%" r={1.9} fill="currentColor" /> : null}
      </g>
    </svg>
  );
});

function branchTrackMeta(b: { ahead: number; behind: number }): string | undefined {
  const track = [b.ahead > 0 ? `↑${b.ahead}` : "", b.behind > 0 ? `↓${b.behind}` : ""]
    .filter(Boolean)
    .join(" ");
  return track || undefined;
}

export function GitTab(props: { session: Session }) {
  const { session } = props;
  const connected = useMesh((s) => s.connection.state === "connected");
  const now = useNow(60_000);
  const [graph, setGraph] = useState<GitGraphResult | null>(null);
  const [loading, setLoading] = useState(false);
  const [selectedBranch, setSelectedBranch] = useState("");
  const [searchText, setSearchText] = useState("");
  const [limit, setLimit] = useState(80);
  const [dirtyOpen, setDirtyOpen] = useState(false);
  const [dirtyFilter, setDirtyFilter] = useState("");
  const [dirtyDiff, setDirtyDiff] = useState<{
    title: string;
    path: string | null;
    diff: string;
    truncated: boolean;
  } | null>(null);
  const [detail, setDetail] = useState<GitCommitDetail | null>(null);
  const [detailFile, setDetailFile] = useState<string | null>(null);
  const [detailFileFilter, setDetailFileFilter] = useState("");
  const [detailFileDiffs, setDetailFileDiffs] = useState<
    Record<string, { diff: string; truncated: boolean }>
  >({});
  const [loadingFileDiff, setLoadingFileDiff] = useState(false);
  const [detailFileErr, setDetailFileErr] = useState<string | null>(null);
  const [loadingDetail, setLoadingDetail] = useState(false);
  const mountedRef = useRef(true);
  const graphReqRef = useRef(0);
  const detailReqRef = useRef(0);
  const fileDiffReqRef = useRef(0);
  const prevConnectedRef = useRef(connected);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      graphReqRef.current += 1;
      detailReqRef.current += 1;
      fileDiffReqRef.current += 1;
    };
  }, []);

  const reload = useCallback(
    async (branchVal: string, queryVal: string, limitVal: number) => {
      const seq = (graphReqRef.current += 1);
      setLoading(true);
      try {
        const data = await loadGitGraph(
          session.id,
          limitVal,
          branchVal || null,
          queryVal.trim() || null,
        );
        if (mountedRef.current && graphReqRef.current === seq) setGraph(data);
      } catch (err) {
        if (mountedRef.current && graphReqRef.current === seq) reportError(err);
      } finally {
        if (mountedRef.current && graphReqRef.current === seq) setLoading(false);
      }
    },
    [session.id],
  );

  useEffect(() => {
    const justDisconnected = prevConnectedRef.current && !connected;
    prevConnectedRef.current = connected;
    if (justDisconnected) {
      graphReqRef.current += 1;
      setLoading(false);
      return;
    }
    const timer = window.setTimeout(
      () => {
        void reload(selectedBranch, searchText, limit);
      },
      searchText ? 220 : 0,
    );
    return () => {
      window.clearTimeout(timer);
      graphReqRef.current += 1;
    };
  }, [reload, selectedBranch, searchText, limit, connected]);

  const closeDirtyDiff = useCallback(() => {
    detailReqRef.current += 1;
    setLoadingDetail(false);
    setDirtyDiff(null);
  }, []);

  const closeDetail = useCallback(() => {
    detailReqRef.current += 1;
    fileDiffReqRef.current += 1;
    setLoadingDetail(false);
    setLoadingFileDiff(false);
    setDetail(null);
    setDetailFile(null);
    setDetailFileDiffs({});
    setDetailFileErr(null);
    setDetailFileFilter("");
  }, []);

  const openCommit = async (sha: string) => {
    const seq = (detailReqRef.current += 1);
    fileDiffReqRef.current += 1;
    setLoadingDetail(true);
    setLoadingFileDiff(false);
    setDetailFileDiffs({});
    setDetailFileErr(null);
    try {
      const d = await loadGitCommit(session.id, sha);
      if (mountedRef.current && detailReqRef.current === seq) {
        setDetail(d);
        setDetailFile(null);
      }
    } catch (err) {
      if (mountedRef.current && detailReqRef.current === seq) reportError(err);
    } finally {
      if (mountedRef.current && detailReqRef.current === seq) setLoadingDetail(false);
    }
  };

  // 整次提交被截断时，点击具体文件按单文件单独拉取其 256 KB Diff，避免被前排大文件挤掉。
  const selectDetailFile = (path: string | null) => {
    const next = path !== null && detailFile === path ? null : path;
    setDetailFile(next);
    const seq = (fileDiffReqRef.current += 1);
    setDetailFileErr(null);
    if (!next || !detail || !detail.truncated || detailFileDiffs[next]) {
      setLoadingFileDiff(false);
      return;
    }
    const commitSeq = detailReqRef.current;
    const sha = detail.sha;
    setLoadingFileDiff(true);
    void (async () => {
      try {
        const res = await loadGitCommit(session.id, sha, next);
        if (
          mountedRef.current &&
          fileDiffReqRef.current === seq &&
          detailReqRef.current === commitSeq
        ) {
          setDetailFileDiffs((prev) => ({
            ...prev,
            [next]: { diff: res.diff, truncated: res.truncated },
          }));
        }
      } catch (err) {
        if (
          mountedRef.current &&
          fileDiffReqRef.current === seq &&
          detailReqRef.current === commitSeq
        ) {
          reportError(err);
          setDetailFileErr("加载该文件 Diff 失败，可再次点击重试");
        }
      } finally {
        if (
          mountedRef.current &&
          fileDiffReqRef.current === seq &&
          detailReqRef.current === commitSeq
        ) {
          setLoadingFileDiff(false);
        }
      }
    })();
  };

  const openDirtyDiff = async (file: GitStatusFile | null) => {
    const seq = (detailReqRef.current += 1);
    setLoadingDetail(true);
    try {
      const res = await loadGitDiff(session.id, file?.path ?? null, Boolean(file?.staged));
      if (mountedRef.current && detailReqRef.current === seq) {
        setDirtyDiff({
          title: file ? `${file.staged ? "已暂存 · " : ""}${file.path}` : "全部未提交改动",
          path: file?.path ?? null,
          diff: res.diff,
          truncated: res.truncated,
        });
      }
    } catch (err) {
      if (mountedRef.current && detailReqRef.current === seq) reportError(err);
    } finally {
      if (mountedRef.current && detailReqRef.current === seq) setLoadingDetail(false);
    }
  };

  const branchGroups = useMemo(() => {
    const branches = graph?.branches ?? [];
    const local = [...branches.filter((b) => !b.remote)].sort((a, b) =>
      a.current === b.current ? 0 : a.current ? -1 : 1,
    );
    const remote = branches.filter((b) => b.remote);
    const groups: {
      label: string;
      options: { value: string; label: string; meta?: string }[];
    }[] = [
      {
        label: "范围",
        options: [{ value: "", label: "全部分支" }],
      },
    ];
    if (local.length > 0) {
      groups.push({
        label: `本地分支 (${local.length})`,
        options: local.map((b) => ({
          value: b.name,
          label: b.current ? `* ${b.name}` : b.name,
          meta: branchTrackMeta(b),
        })),
      });
    }
    if (remote.length > 0) {
      groups.push({
        label: `远程分支 (${remote.length})`,
        options: remote.map((b) => ({ value: b.name, label: b.name })),
      });
    }
    return groups;
  }, [graph?.branches]);

  useEffect(() => {
    if (!dirtyDiff && !detail) return;
    return registerBackHandler(() => {
      if (dirtyDiff) {
        closeDirtyDiff();
        return true;
      }
      if (detail) {
        closeDetail();
        return true;
      }
      return false;
    });
  }, [dirtyDiff, detail, closeDirtyDiff, closeDetail]);

  const dirtyCount = graph?.dirty_files.length ?? 0;
  useEffect(() => {
    if (dirtyCount < 6 && dirtyFilter) setDirtyFilter("");
  }, [dirtyCount, dirtyFilter]);

  const dirtyKeyword = dirtyCount >= 6 ? dirtyFilter.trim().toLowerCase() : "";
  const visibleDirtyFiles = useMemo(() => {
    const files = graph?.dirty_files ?? [];
    if (!dirtyKeyword) return files;
    return files.filter((f) => f.path.toLowerCase().includes(dirtyKeyword));
  }, [graph?.dirty_files, dirtyKeyword]);

  const detailFileKeyword = detailFileFilter.trim().toLowerCase();
  const visibleDetailFiles = useMemo(() => {
    const files = detail?.files ?? [];
    if (!detailFileKeyword) return files;
    return files.filter((f) => f.path.toLowerCase().includes(detailFileKeyword));
  }, [detail?.files, detailFileKeyword]);

  const rows = useMemo(() => layoutGitGraph(graph?.commits ?? []), [graph?.commits]);

  if (dirtyDiff) {
    return (
      <div className={styles.root}>
        <div className={styles.header}>
          <IconButton title="返回" onClick={closeDirtyDiff}>
            <Icon name="back" size={14} />
          </IconButton>
          <span className={styles.detailTitle}>{dirtyDiff.title}</span>
          {dirtyDiff.path ? (
            <Button
              size="xs"
              onClick={() => {
                insertToComposer(session.id, dirtyDiff.path!);
                toast(`已插入引用 ${dirtyDiff.path}`);
              }}
            >
              引用
            </Button>
          ) : null}
        </div>
        <div className={styles.detailBody}>
          {dirtyDiff.truncated ? <div className={styles.sectionLabel}>前 256 KB</div> : null}
          {dirtyDiff.diff ? (
            <DiffLines diff={dirtyDiff.diff} />
          ) : (
            <div className={styles.empty}>无文本差异</div>
          )}
        </div>
      </div>
    );
  }

  if (detail) {
    const useRemoteFile = Boolean(detailFile && detail.truncated);
    const remoteFile = useRemoteFile && detailFile ? detailFileDiffs[detailFile] : undefined;
    const shownDiff = useRemoteFile
      ? (remoteFile?.diff ?? null)
      : filterDiffByFile(detail.diff, detailFile);
    const shownTruncated = useRemoteFile ? Boolean(remoteFile?.truncated) : detail.truncated;
    return (
      <div className={styles.root}>
        <div className={styles.header}>
          <IconButton title="返回" onClick={closeDetail}>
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
          {graph?.commits
            .find((c) => c.sha === detail.sha)
            ?.refs.map((ref) => (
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
                onClick={() => selectDetailFile(null)}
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
              onChange={setDetailFileFilter}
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
                onClick={() => selectDetailFile(f.path)}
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
  }

  return (
    <div className={styles.root}>
      <div className={styles.header}>
        <div className={styles.branchSelect}>
          <SearchableSelect
            value={selectedBranch}
            groups={branchGroups}
            icon="branch"
            wide
            searchPlaceholder="搜索分支…"
            emptyText="没有匹配的分支"
            onChange={(v) => {
              detailReqRef.current += 1;
              setLoadingDetail(false);
              setSelectedBranch(v);
              setLimit(80);
            }}
          />
        </div>
        {graph && graph.dirty_files.length > 0 ? (
          <button
            type="button"
            className={dirtyOpen ? `${styles.dirtyChip} ${styles.dirtyChipOn}` : styles.dirtyChip}
            onClick={() => setDirtyOpen((v) => !v)}
          >
            {graph.dirty_files.length} 项未提交
          </button>
        ) : null}
        <IconButton title="刷新" onClick={() => void reload(selectedBranch, searchText, limit)}>
          <Icon name="refresh" size={14} />
        </IconButton>
      </div>

      <FilterInput
        variant="bar"
        value={searchText}
        placeholder="搜索提交信息或 SHA…"
        clearLabel="清空"
        onChange={setSearchText}
      />

      <div className={styles.list}>
        {dirtyOpen && graph && graph.dirty_files.length > 0 ? (
          <div className={styles.dirtyBox}>
            <div className={styles.dirtyHead}>
              <span>未提交改动 ({graph.dirty_files.length})</span>
              <Button size="xs" onClick={() => void openDirtyDiff(null)}>
                全部 Diff
              </Button>
            </div>
            {graph.dirty_files.length >= 6 ? (
              <FilterInput
                variant="compact"
                className={styles.inlineFilter}
                value={dirtyFilter}
                placeholder="筛选未提交文件…"
                clearLabel="清空未提交文件筛选"
                onChange={setDirtyFilter}
              />
            ) : null}
            {visibleDirtyFiles.map((f, i) => (
              <button
                key={`${f.path}-${f.staged ? "s" : "u"}-${i}`}
                type="button"
                className={styles.fileRow}
                onClick={() => void openDirtyDiff(f)}
              >
                <span className={styles.fileStatus} data-st={f.status}>
                  {f.status}
                </span>
                <span className={styles.filePath}>{f.path}</span>
                {f.staged ? <Tag accent>暂存</Tag> : null}
              </button>
            ))}
          </div>
        ) : null}

        {loadingDetail ? <div className={styles.empty}>正在加载…</div> : null}
        {loading && !graph ? (
          <div className={styles.empty}>正在读取 Git…</div>
        ) : rows.length === 0 ? (
          <div className={styles.empty}>暂无提交记录</div>
        ) : (
          <>
            {rows.map((row) => {
              const { commit } = row;
              const age = relAgo(commit.timestamp, now);
              const summary = [commit.short_sha, commit.author, age].join(" · ");
              return (
                <button
                  key={commit.sha}
                  type="button"
                  className={styles.commitRow}
                  title={[commit.message, summary, ...commit.refs].join("\n")}
                  onClick={() => void openCommit(commit.sha)}
                >
                  <CommitRail row={row} />
                  <span className={styles.commitText}>{commit.message}</span>
                  {commit.refs.length > 0 && (
                    <span className={styles.refPill} title={commit.refs.join(" · ")}>
                      <Icon name="branch" size={12} />
                      <span>{commit.refs[0]}</span>
                      {commit.refs.length > 1 && <span>+{commit.refs.length - 1}</span>}
                    </span>
                  )}
                  <span className={styles.commitMeta}>
                    {commit.author} · {age}
                  </span>
                </button>
              );
            })}
            {rows.length >= limit && limit < 200 ? (
              <div className={styles.moreBar}>
                <Button size="xs" onClick={() => setLimit((n) => Math.min(200, n + 60))}>
                  加载更多
                </Button>
              </div>
            ) : null}
          </>
        )}
      </div>
    </div>
  );
}
