// 工作区「Git」标签页（只读增强）：本地/远程分支筛选、未提交改动直看 Diff、提交搜索、拓扑提交图与按文件查看单次提交 Diff。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { Button, IconButton, Tag } from "../../components/controls";
import { SearchableSelect } from "../../components/SearchableSelect";
import { registerBackHandler } from "../../state/back";
import { reportError } from "../../state/errors";
import { relAgo } from "../../state/format";
import type { GitCommitDetail, GitStatusFile, Session } from "../../state/types";
import {
  loadGitBranchDiff,
  loadGitCommit,
  loadGitDiff,
  loadGitGraph,
  type GitGraphResult,
} from "../../state/workspace";
import { openWorkspaceFile } from "../../state/ui";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { useMesh } from "../../state/store";
import { useNow } from "../hooks";
import { FilterInput } from "./FilterInput";
import { GitCommitDetailPane, GitDirtyDiffPane } from "./GitCommitDetail";
import { ConcurrentRepoBanner, GitModeBar } from "./GitHeaderExtras";
import { layoutGitGraph } from "./gitGraph";
import { CommitRail } from "./gitRail";
import { WorktreeDialog } from "./WorktreeDialog";
import styles from "./GitTab.module.css";

const EMPTY_REFS: readonly string[] = [];

function branchTrackMeta(b: { ahead: number; behind: number }): string | undefined {
  const track = [b.ahead > 0 ? `↑${b.ahead}` : "", b.behind > 0 ? `↓${b.behind}` : ""]
    .filter(Boolean)
    .join(" ");
  return track || undefined;
}

export function GitTab(props: { session: Session; active?: boolean }) {
  const { session, active = true } = props;
  const connected = useMesh((s) => s.connection.state === "connected");
  const now = useNow(active ? 60_000 : null);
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
    staged: boolean;
    diff: string;
    truncated: boolean;
  } | null>(null);
  const [viewMode, setViewMode] = useState<"history" | "branch">("history");
  const [ignoreWs, setIgnoreWs] = useState(false);
  const [branchDiff, setBranchDiff] = useState<{
    current_branch: string | null;
    base_ref: string | null;
    files: GitCommitDetail["files"];
    diff: string;
    truncated: boolean;
    note?: string | null;
  } | null>(null);
  const [loadingBranchDiff, setLoadingBranchDiff] = useState(false);
  const [wtOpen, setWtOpen] = useState(false);
  const allSessions = useMesh((s) => s.sessions);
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
      if (useMesh.getState().connection.state !== "connected") return;
      const epoch = currentHubEpoch();
      const seq = (graphReqRef.current += 1);
      setLoading(true);
      try {
        const data = await loadGitGraph(
          session.id,
          limitVal,
          branchVal || null,
          queryVal.trim() || null,
        );
        if (mountedRef.current && graphReqRef.current === seq && isHubEpoch(epoch)) setGraph(data);
      } catch (err) {
        if (mountedRef.current && graphReqRef.current === seq && isHubEpoch(epoch))
          reportError(err);
      } finally {
        if (mountedRef.current && graphReqRef.current === seq) setLoading(false);
      }
    },
    [session.id],
  );

  useEffect(() => {
    const justDisconnected = prevConnectedRef.current && !connected;
    prevConnectedRef.current = connected;
    if (!connected) {
      if (justDisconnected) {
        graphReqRef.current += 1;
        setLoading(false);
      }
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

  const reloadBranchDiff = useCallback(
    async (ws: boolean) => {
      if (useMesh.getState().connection.state !== "connected") return;
      const seq = (detailReqRef.current += 1);
      setLoadingBranchDiff(true);
      try {
        const res = await loadGitBranchDiff(session.id, null, undefined, ws);
        if (mountedRef.current && detailReqRef.current === seq) {
          setBranchDiff(res);
        }
      } catch (err) {
        if (mountedRef.current && detailReqRef.current === seq) reportError(err);
      } finally {
        if (mountedRef.current && detailReqRef.current === seq) setLoadingBranchDiff(false);
      }
    },
    [session.id],
  );

  useEffect(() => {
    if (viewMode === "branch" && connected) void reloadBranchDiff(ignoreWs);
  }, [viewMode, ignoreWs, connected, reloadBranchDiff]);

  const concurrentCount = useMemo(() => {
    const myCwd = session.cwd?.trim();
    const repoRoot = graph?.repo_root?.trim();
    if (!myCwd && !repoRoot) return 0;
    return allSessions.filter((s) => {
      if (s.id === session.id || s.archived) return false;
      const other = s.cwd?.trim();
      if (!other) return false;
      if (myCwd && other === myCwd) return true;
      if (repoRoot && (other === repoRoot || other.startsWith(`${repoRoot}/`))) return true;
      return false;
    }).length;
  }, [allSessions, session.id, session.cwd, graph?.repo_root]);

  const openCommit = async (sha: string, ws = ignoreWs) => {
    const seq = (detailReqRef.current += 1);
    fileDiffReqRef.current += 1;
    setLoadingDetail(true);
    setLoadingFileDiff(false);
    setDetailFileDiffs({});
    setDetailFileErr(null);
    try {
      const d = ws
        ? await loadGitCommit(session.id, sha, undefined, true)
        : await loadGitCommit(session.id, sha);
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
  const selectDetailFile = useCallback(
    (path: string | null) => {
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
    },
    [detail, detailFile, detailFileDiffs, session.id],
  );

  const openDirtyDiff = async (file: GitStatusFile | null, ws = ignoreWs) => {
    const seq = (detailReqRef.current += 1);
    setLoadingDetail(true);
    try {
      const res = await loadGitDiff(session.id, file?.path ?? null, Boolean(file?.staged), ws);
      if (mountedRef.current && detailReqRef.current === seq) {
        setDirtyDiff({
          title: file ? `${file.staged ? "已暂存 · " : ""}${file.path}` : "全部未提交改动",
          path: file?.path ?? null,
          staged: Boolean(file?.staged),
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

  const toggleIgnoreWs = useCallback(() => {
    const next = !ignoreWs;
    setIgnoreWs(next);
    if (dirtyDiff) {
      void openDirtyDiff(
        dirtyDiff.path ? { path: dirtyDiff.path, status: "M", staged: dirtyDiff.staged } : null,
        next,
      );
    } else if (detail) {
      void openCommit(detail.sha, next);
    }
  }, [ignoreWs, dirtyDiff, detail]);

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
    if (!active || (!dirtyDiff && !detail)) return;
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
  }, [active, dirtyDiff, detail, closeDirtyDiff, closeDetail]);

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

  const rows = useMemo(() => layoutGitGraph(graph?.commits ?? []), [graph?.commits]);
  const detailRefs = useMemo(
    () =>
      detail ? (graph?.commits.find((c) => c.sha === detail.sha)?.refs ?? EMPTY_REFS) : EMPTY_REFS,
    [detail, graph?.commits],
  );
  const showingSub = Boolean(dirtyDiff || detail);

  return (
    <>
      {dirtyDiff ? (
        <GitDirtyDiffPane
          sessionId={session.id}
          title={dirtyDiff.title}
          path={dirtyDiff.path}
          diff={dirtyDiff.diff}
          truncated={dirtyDiff.truncated}
          ignoreWhitespace={ignoreWs}
          onToggleIgnoreWhitespace={toggleIgnoreWs}
          onClose={closeDirtyDiff}
        />
      ) : detail ? (
        <GitCommitDetailPane
          sessionId={session.id}
          detail={detail}
          refs={detailRefs}
          now={now}
          detailFile={detailFile}
          detailFileFilter={detailFileFilter}
          detailFileDiffs={detailFileDiffs}
          loadingFileDiff={loadingFileDiff}
          detailFileErr={detailFileErr}
          ignoreWhitespace={ignoreWs}
          onToggleIgnoreWhitespace={toggleIgnoreWs}
          onClose={closeDetail}
          onSelectFile={selectDetailFile}
          onFileFilterChange={setDetailFileFilter}
        />
      ) : null}
      {wtOpen ? (
        <WorktreeDialog
          session={session}
          currentBranch={graph?.branch ?? null}
          onClose={() => setWtOpen(false)}
          onCreated={(_info, bound) => {
            if (bound) void reload(selectedBranch, searchText, limit);
          }}
        />
      ) : null}
      <div hidden={showingSub} className={styles.root}>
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

        <GitModeBar
          viewMode={viewMode}
          ignoreWhitespace={ignoreWs}
          onSelectMode={setViewMode}
          onToggleIgnoreWhitespace={() => setIgnoreWs((v) => !v)}
          onOpenWorktree={() => setWtOpen(true)}
        />
        <ConcurrentRepoBanner count={concurrentCount} onCreateWorktree={() => setWtOpen(true)} />

        {viewMode === "branch" ? (
          loadingBranchDiff ? (
            <div className={styles.empty}>正在计算分支总改动…</div>
          ) : branchDiff ? (
            <GitDirtyDiffPane
              sessionId={session.id}
              title={
                branchDiff.base_ref
                  ? `${branchDiff.base_ref}...${branchDiff.current_branch ?? "HEAD"}`
                  : "分支总改动"
              }
              path={null}
              diff={branchDiff.diff}
              truncated={branchDiff.truncated}
              ignoreWhitespace={ignoreWs}
              onToggleIgnoreWhitespace={() => setIgnoreWs((v) => !v)}
              onClose={() => setViewMode("history")}
              note={branchDiff.note}
            />
          ) : (
            <div className={styles.empty}>暂无分支改动数据</div>
          )
        ) : (
          <>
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
                    <div
                      key={`${f.path}-${f.staged ? "s" : "u"}-${i}`}
                      className={styles.fileRowWrap}
                    >
                      <button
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
                      <IconButton
                        title="在文件面板打开"
                        onClick={() => openWorkspaceFile(session.id, f.path)}
                      >
                        <Icon name="external" size={12} />
                      </IconButton>
                    </div>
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
          </>
        )}
      </div>
    </>
  );
}
