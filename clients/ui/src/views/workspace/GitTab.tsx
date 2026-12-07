// 工作区「提交图」标签页：分支与工作树脏态、拓扑提交图、点击提交查看变更文件与 diff。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, Tag } from "../../components/controls";
import { reportError } from "../../state/errors";
import { relAgo } from "../../state/format";
import type { GitCommitDetail, GitCommitInfo, Session } from "../../state/types";
import { loadGitCommit, loadGitGraph, type GitGraphResult } from "../../state/workspace";
import styles from "./GitTab.module.css";

interface GraphRow {
  commit: GitCommitInfo;
  lane: number;
  parentLanes: number[];
  maxLanes: number;
}

/** 轻量拓扑泳道分配：为每条提交计算主泳道与父提交连线坐标。 */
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
    // 合并指向同一父提交的重复泳道。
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

export function GitTab(props: { session: Session }) {
  const { session } = props;
  const [graph, setGraph] = useState<GitGraphResult | null>(null);
  const [loading, setLoading] = useState(false);
  const [detail, setDetail] = useState<GitCommitDetail | null>(null);
  const [loadingDetail, setLoadingDetail] = useState(false);
  const mountedRef = useRef(true);
  const graphReqRef = useRef(0);
  const commitReqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const reload = useCallback(async () => {
    const seq = (graphReqRef.current += 1);
    setLoading(true);
    try {
      const data = await loadGitGraph(session.id, 80);
      if (mountedRef.current && graphReqRef.current === seq) setGraph(data);
    } catch (err) {
      if (mountedRef.current && graphReqRef.current === seq) reportError(err);
    } finally {
      if (mountedRef.current && graphReqRef.current === seq) setLoading(false);
    }
  }, [session.id]);

  useEffect(() => {
    setGraph(null);
    setDetail(null);
    void reload();
  }, [reload]);

  const openCommit = async (sha: string) => {
    const seq = (commitReqRef.current += 1);
    setLoadingDetail(true);
    try {
      const d = await loadGitCommit(session.id, sha);
      if (mountedRef.current && commitReqRef.current === seq) setDetail(d);
    } catch (err) {
      if (mountedRef.current && commitReqRef.current === seq) reportError(err);
    } finally {
      if (mountedRef.current && commitReqRef.current === seq) setLoadingDetail(false);
    }
  };

  const rows = useMemo(() => computeGraphRows(graph?.commits ?? []), [graph?.commits]);

  if (detail) {
    const diffLines = detail.diff ? detail.diff.split(/\r?\n/) : [];
    return (
      <div className={styles.root}>
        <div className={styles.head}>
          <IconButton title="返回提交图" onClick={() => setDetail(null)}>
            <Icon name="back" size={14} />
          </IconButton>
          <span className={styles.shaBadge}>{detail.sha.slice(0, 7)}</span>
          <span className={styles.headTitle}>{detail.message}</span>
        </div>
        <div className={styles.detailScroll}>
          <div className={styles.meta}>
            {detail.author} · {relAgo(detail.timestamp, Date.now())}
          </div>
          <div className={styles.filesSection}>
            <div className={styles.sectionLabel}>变更文件 ({detail.files.length})</div>
            {detail.files.map((f) => (
              <div key={f.path} className={styles.fileRow}>
                <span className={styles.fileStatus}>{f.status}</span>
                <span className={styles.filePath}>{f.path}</span>
                <span className={styles.fileStat}>
                  {f.additions > 0 ? <span className={styles.add}>+{f.additions}</span> : null}
                  {f.deletions > 0 ? <span className={styles.del}>-{f.deletions}</span> : null}
                </span>
              </div>
            ))}
          </div>
          <div className={styles.diffSection}>
            <div className={styles.sectionLabel}>
              差异详情{detail.truncated ? "（已截断前 128 KB）" : ""}
            </div>
            <pre className={styles.diffPre}>
              {diffLines.map((line, idx) => (
                <div key={idx} className={diffLineClass(line)}>
                  {line || " "}
                </div>
              ))}
            </pre>
          </div>
        </div>
      </div>
    );
  }

  return (
    <div className={styles.root}>
      <div className={styles.head}>
        <span className={styles.branch}>
          <Icon name="branch" size={13} />
          {graph?.branch ?? session.worktree_branch ?? "—"}
        </span>
        {graph && graph.dirty_count > 0 ? (
          <Tag>{graph.dirty_count} 项未提交</Tag>
        ) : (
          <span className={styles.clean}>工作区干净</span>
        )}
        <span className={styles.spacer} />
        <IconButton title="刷新提交图" onClick={() => void reload()}>
          <Icon name="refresh" size={14} spin={loading} />
        </IconButton>
      </div>

      {graph && graph.branches.length > 1 ? (
        <div className={styles.branches}>
          {graph.branches.slice(0, 12).map((b) => (
            <span
              key={b.name}
              className={b.current ? `${styles.branchChip} ${styles.branchCur}` : styles.branchChip}
            >
              {b.name}
            </span>
          ))}
        </div>
      ) : null}

      <div className={styles.list}>
        {loadingDetail ? <div className={styles.empty}>正在加载提交详情…</div> : null}
        {loading && rows.length === 0 ? (
          <div className={styles.empty}>正在读取 Git 提交图…</div>
        ) : rows.length === 0 ? (
          <div className={styles.empty}>当前目录暂无 Git 提交记录</div>
        ) : (
          rows.map((row) => {
            const width = Math.max(row.maxLanes, 2) * 14 + 8;
            const cx = row.lane * 14 + 10;
            return (
              <button
                key={row.commit.sha}
                type="button"
                className={styles.commitRow}
                onClick={() => void openCommit(row.commit.sha)}
              >
                <svg className={styles.rail} width={width} height={38} aria-hidden="true">
                  <line x1={cx} y1={0} x2={cx} y2={19} className={styles.railLine} />
                  {row.parentLanes.map((pl, idx) => (
                    <line
                      key={idx}
                      x1={cx}
                      y1={19}
                      x2={pl * 14 + 10}
                      y2={38}
                      className={styles.railLine}
                    />
                  ))}
                  <circle cx={cx} cy={19} r={3.6} className={styles.railNode} />
                </svg>
                <span className={styles.commitBody}>
                  <span className={styles.commitTop}>
                    <span className={styles.commitMsg}>{row.commit.message}</span>
                    {row.commit.refs.slice(0, 2).map((r) => (
                      <span key={r} className={styles.refPill}>
                        {r}
                      </span>
                    ))}
                  </span>
                  <span className={styles.commitMeta}>
                    <span>{row.commit.short_sha}</span>
                    <span>{row.commit.author}</span>
                    <span>{relAgo(row.commit.timestamp, Date.now())}</span>
                  </span>
                </span>
              </button>
            );
          })
        )}
      </div>
    </div>
  );
}
