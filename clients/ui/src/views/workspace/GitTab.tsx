// 工作区「Git」标签页（只读增强）：本地/远程分支筛选、未提交改动直看 Diff、提交搜索、拓扑提交图与按文件查看单次提交 Diff。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import { SearchableSelect } from "../../components/SearchableSelect";
import { registerBackHandler } from "../../state/back";
import { reportError } from "../../state/errors";
import { relAgo } from "../../state/format";
import type { GitCommitDetail, GitCommitInfo, GitStatusFile, Session } from "../../state/types";
import { copyText, insertToComposer } from "../../state/ui";
import {
  loadGitCommit,
  loadGitDiff,
  loadGitGraph,
  type GitGraphResult,
} from "../../state/workspace";
import { toast } from "../../state/store";
import { useNow } from "../hooks";
import styles from "./GitTab.module.css";

interface GraphRow {
  commit: GitCommitInfo;
  lane: number;
  parentLanes: number[];
  maxLanes: number;
}

function computeGraphRows(commits: GitCommitInfo[]): GraphRow[] {
  const active: (string | null)[] = [];
  const rows: GraphRow[] = [];
  for (const commit of commits) {
    let lane = active.indexOf(commit.sha);
    if (lane === -1) {
      lane = active.indexOf(null);
      if (lane === -1) {
        lane = active.length;
        active.push(commit.sha);
      } else {
        active[lane] = commit.sha;
      }
    }
    const parentLanes: number[] = [];
    const firstParent = commit.parents[0];
    if (firstParent === undefined) {
      active[lane] = null;
    } else {
      active[lane] = firstParent;
      parentLanes.push(lane);
      for (let i = 1; i < commit.parents.length; i += 1) {
        const p = commit.parents[i];
        if (p === undefined) continue;
        let pLane = active.indexOf(p);
        if (pLane === -1) {
          pLane = active.indexOf(null);
          if (pLane === -1) {
            pLane = active.length;
            active.push(p);
          } else {
            active[pLane] = p;
          }
        }
        parentLanes.push(pLane);
      }
    }
    for (let i = 0; i < active.length; i += 1) {
      const val = active[i];
      if (val && active.indexOf(val) !== i) active[i] = null;
    }
    rows.push({
      commit,
      lane: Math.min(lane, 5),
      parentLanes: parentLanes.map((l) => Math.min(l, 5)),
      maxLanes: Math.min(Math.max(active.length, lane + 1), 6),
    });
  }
  return rows;
}

function diffLineClass(line: string): string | undefined {
  if (line.startsWith("+") && !line.startsWith("+++")) return styles.diffAdd;
  if (line.startsWith("-") && !line.startsWith("---")) return styles.diffDel;
  if (line.startsWith("@@")) return styles.diffHunk;
  return styles.diffCtx;
}

/** 按文件路径从完整 patch 中抽取单个文件的 diff 段落。 */
function filterDiffByFile(diff: string, filePath: string | null): string {
  if (!filePath) return diff;
  const sections = diff.split(/(?=^diff --git )/m);
  const matched = sections.filter((sec) => {
    const first = sec.split("\n", 1)[0] ?? "";
    return first.endsWith(` b/${filePath}`) || first.includes(` a/${filePath} b/`);
  });
  return matched.length > 0 ? matched.join("") : diff;
}

function branchTrackMeta(b: { ahead: number; behind: number }): string | undefined {
  const track = [b.ahead > 0 ? `↑${b.ahead}` : "", b.behind > 0 ? `↓${b.behind}` : ""]
    .filter(Boolean)
    .join(" ");
  return track || undefined;
}

export function GitTab(props: { session: Session }) {
  const { session } = props;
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
  const [loadingDetail, setLoadingDetail] = useState(false);
  const mountedRef = useRef(true);
  const graphReqRef = useRef(0);
  const detailReqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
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
    const timer = window.setTimeout(
      () => {
        void reload(selectedBranch, searchText, limit);
      },
      searchText ? 220 : 0,
    );
    return () => window.clearTimeout(timer);
  }, [reload, selectedBranch, searchText, limit]);

  const openCommit = async (sha: string) => {
    const seq = (detailReqRef.current += 1);
    setLoadingDetail(true);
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
        setDirtyDiff(null);
        return true;
      }
      if (detail) {
        setDetail(null);
        setDetailFileFilter("");
        return true;
      }
      return false;
    });
  }, [dirtyDiff, detail]);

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

  const rows = useMemo(() => computeGraphRows(graph?.commits ?? []), [graph?.commits]);

  if (dirtyDiff) {
    return (
      <div className={styles.root}>
        <div className={styles.header}>
          <IconButton title="返回" onClick={() => setDirtyDiff(null)}>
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
          {dirtyDiff.truncated ? <div className={styles.sectionLabel}>前 128 KB</div> : null}
          {dirtyDiff.diff ? (
            <pre className={styles.diff}>
              {dirtyDiff.diff.split("\n").map((line, i) => (
                <div key={i} className={diffLineClass(line)}>
                  {line || " "}
                </div>
              ))}
            </pre>
          ) : (
            <div className={styles.empty}>无文本差异</div>
          )}
        </div>
      </div>
    );
  }

  if (detail) {
    const shownDiff = filterDiffByFile(detail.diff, detailFile);
    return (
      <div className={styles.root}>
        <div className={styles.header}>
          <IconButton
            title="返回"
            onClick={() => {
              setDetail(null);
              setDetailFileFilter("");
            }}
          >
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
          <div className={styles.sectionLabel}>
            变更文件 ({detail.files.length})
            {detailFile ? (
              <button
                type="button"
                className={styles.clearFilter}
                onClick={() => setDetailFile(null)}
              >
                查看全部
              </button>
            ) : null}
          </div>
          {detail.files.length >= 6 ? (
            <div className={styles.inlineFilter}>
              <Icon name="search" size={12} />
              <input
                value={detailFileFilter}
                placeholder="筛选变更文件…"
                onChange={(e) => setDetailFileFilter(e.target.value)}
              />
              {detailFileFilter ? (
                <button
                  type="button"
                  className={styles.clearBtn}
                  aria-label="清空文件筛选"
                  onClick={() => setDetailFileFilter("")}
                >
                  <Icon name="x" size={11} />
                </button>
              ) : null}
            </div>
          ) : null}
          <div className={styles.fileList}>
            {visibleDetailFiles.map((f) => (
              <button
                key={f.path}
                type="button"
                className={
                  detailFile === f.path ? `${styles.fileRow} ${styles.fileRowOn}` : styles.fileRow
                }
                onClick={() => setDetailFile((cur) => (cur === f.path ? null : f.path))}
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
          <div className={styles.sectionLabel}>Diff{detail.truncated ? "（前 128 KB）" : ""}</div>
          <pre className={styles.diff}>
            {shownDiff.split("\n").map((line, i) => (
              <div key={i} className={diffLineClass(line)}>
                {line || " "}
              </div>
            ))}
          </pre>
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
            searchPlaceholder="搜索分支（支持多关键词）…"
            emptyText="没有匹配的分支"
            onChange={(v) => {
              setSelectedBranch(v);
              setLimit(80);
            }}
          />
        </div>
        {graph ? (
          graph.dirty_count > 0 ? (
            <button
              type="button"
              className={dirtyOpen ? `${styles.dirtyChip} ${styles.dirtyChipOn}` : styles.dirtyChip}
              onClick={() => setDirtyOpen((v) => !v)}
            >
              {graph.dirty_count} 项未提交
            </button>
          ) : (
            <span className={styles.clean}>干净</span>
          )
        ) : null}
        <IconButton title="刷新" onClick={() => void reload(selectedBranch, searchText, limit)}>
          <Icon name="refresh" size={14} />
        </IconButton>
      </div>

      <div className={styles.searchBar}>
        <Icon name="search" size={13} />
        <input
          value={searchText}
          placeholder="搜索提交信息或 SHA…"
          onChange={(e) => setSearchText(e.target.value)}
        />
        {searchText ? (
          <button
            type="button"
            className={styles.clearBtn}
            aria-label="清空"
            onClick={() => setSearchText("")}
          >
            <Icon name="x" size={12} />
          </button>
        ) : null}
      </div>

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
              <div className={styles.inlineFilter}>
                <Icon name="search" size={12} />
                <input
                  value={dirtyFilter}
                  placeholder="筛选未提交文件…"
                  onChange={(e) => setDirtyFilter(e.target.value)}
                />
                {dirtyFilter ? (
                  <button
                    type="button"
                    className={styles.clearBtn}
                    aria-label="清空未提交文件筛选"
                    onClick={() => setDirtyFilter("")}
                  >
                    <Icon name="x" size={11} />
                  </button>
                ) : null}
              </div>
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
            {rows.map((r) => {
              const svgW = Math.max(20, r.maxLanes * 14 + 8);
              const cx = r.lane * 14 + 8;
              return (
                <button
                  key={r.commit.sha}
                  type="button"
                  className={styles.commitRow}
                  onClick={() => void openCommit(r.commit.sha)}
                >
                  <svg
                    className={styles.graphSvg}
                    width={svgW}
                    height={38}
                    viewBox={`0 0 ${svgW} 38`}
                  >
                    <line x1={cx} y1={0} x2={cx} y2={38} className={styles.laneLine} />
                    {r.parentLanes
                      .filter((pl) => pl !== r.lane)
                      .map((pl) => (
                        <path
                          key={pl}
                          d={`M ${cx} 19 C ${cx} 30, ${pl * 14 + 8} 28, ${pl * 14 + 8} 38`}
                          className={styles.mergeLine}
                        />
                      ))}
                    <circle cx={cx} cy={19} r={3.5} className={styles.node} data-lane={r.lane} />
                  </svg>
                  <div className={styles.commitBody}>
                    <div className={styles.commitMsg}>
                      {r.commit.refs.slice(0, 2).map((ref) => (
                        <span key={ref} className={styles.refPill} title={ref}>
                          {ref}
                        </span>
                      ))}
                      <span className={styles.commitText}>{r.commit.message}</span>
                    </div>
                    <div className={styles.commitMeta}>
                      <span className={styles.sha}>{r.commit.short_sha}</span>
                      <span>{r.commit.author}</span>
                      <span>{relAgo(r.commit.timestamp, now)}</span>
                    </div>
                  </div>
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
