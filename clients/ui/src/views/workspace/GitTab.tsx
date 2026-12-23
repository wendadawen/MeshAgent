// 工作区「Git」标签页（只读增强）：本地/远程分支筛选、未提交改动直看 Diff、提交搜索、拓扑提交图与按文件查看单次提交 Diff。

import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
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
import { clearGitCommitRequest, openWorkspaceFile } from "../../state/ui";
import { useMesh } from "../../state/store";
import { useHubSlotGuard, useNow } from "../hooks";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { FilterInput } from "./FilterInput";
import { GitCommitDetailPane, GitDirtyDiffPane } from "./GitCommitDetail";
import { GitModeBar } from "./GitHeaderExtras";
import { buildBranchGroups, layoutGitGraph, type GraphRow } from "./gitGraph";
import layout from "../../components/layout.module.css";
import styles from "./GitTab.module.css";
import chrome from "./workspaceChrome.module.css";

const EMPTY_REFS: readonly string[] = [];
const LANE_W = 12;
const ROW_VIEW_H = 24;
const laneX = (lane: number) => 6 + lane * LANE_W;

const CommitRail = memo(function CommitRail({ row }: { row: GraphRow }) {
  const width = row.columns * LANE_W;
  const x = laneX(row.lane);
  const merge = row.commit.parents.length > 1;
  return (
    <svg
      className={styles.graphSvg}
      width={width}
      height={ROW_VIEW_H}
      viewBox={`0 0 ${width} ${ROW_VIEW_H}`}
      aria-hidden="true"
    >
      {row.edges.map(({ from, to, color, part }, i) => {
        const a = laneX(from);
        const b = laneX(to);
        const start = part === "out" ? 12 : 0;
        const end = part === "in" ? 12 : ROW_VIEW_H;
        const d =
          a === b
            ? `M${a} ${start}V${end}`
            : part === "in"
              ? `M${a} 0 Q${a} 12 ${b} 12`
              : `M${a} 12 Q${b} 12 ${b} ${ROW_VIEW_H}`;
        return <path key={i} d={d} data-track={color} />;
      })}
      <g data-track={row.color}>
        <circle cx={x} cy={12} r={merge ? 4.5 : 4} className={merge ? styles.merge : styles.node} />
        {merge ? <circle cx={x} cy={12} r={1.9} fill="currentColor" /> : null}
      </g>
    </svg>
  );
});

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
  const [detail, setDetail] = useState<GitCommitDetail | null>(null);
  const [detailFile, setDetailFile] = useState<string | null>(null);
  const [detailFileFilter, setDetailFileFilter] = useState("");
  const [detailFileDiffs, setDetailFileDiffs] = useState<
    Record<string, { diff: string; truncated: boolean }>
  >({});
  const [loadingFileDiff, setLoadingFileDiff] = useState(false);
  const [detailFileErr, setDetailFileErr] = useState<string | null>(null);
  const [loadingDetail, setLoadingDetail] = useState(false);
  const guard = useHubSlotGuard<"graph" | "detail" | "fileDiff">();
  const gitCommitRequest = useMesh((s) => s.gitCommitRequest);
  const prevConnectedRef = useRef(connected);

  const reload = useCallback(
    async (branchVal: string, queryVal: string, limitVal: number) => {
      if (useMesh.getState().connection.state !== "connected") return;
      const alive = guard.begin("graph");
      setLoading(true);
      try {
        const data = await loadGitGraph(
          session.id,
          limitVal,
          branchVal || null,
          queryVal.trim() || null,
        );
        if (alive()) setGraph(data);
      } catch (err) {
        if (alive()) reportError(err);
      } finally {
        if (alive()) setLoading(false);
      }
    },
    [session.id, guard],
  );

  useEffect(() => {
    const justDisconnected = prevConnectedRef.current && !connected;
    prevConnectedRef.current = connected;
    if (!connected) {
      if (justDisconnected) {
        guard.invalidate("graph");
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
      guard.invalidate("graph");
    };
  }, [reload, selectedBranch, searchText, limit, connected, session.cwd, guard]);

  const closeDirtyDiff = useCallback(() => {
    guard.invalidate("detail");
    setLoadingDetail(false);
    setDirtyDiff(null);
  }, [guard]);

  const closeDetail = useCallback(() => {
    guard.invalidate("detail");
    guard.invalidate("fileDiff");
    setLoadingDetail(false);
    setLoadingFileDiff(false);
    setDetail(null);
    setDetailFile(null);
    setDetailFileDiffs({});
    setDetailFileErr(null);
    setDetailFileFilter("");
  }, [guard]);

  const reloadBranchDiff = useCallback(
    async (ws: boolean) => {
      if (useMesh.getState().connection.state !== "connected") return;
      const alive = guard.begin("detail");
      setLoadingBranchDiff(true);
      try {
        const res = await loadGitBranchDiff(session.id, null, undefined, ws);
        if (alive()) setBranchDiff(res);
      } catch (err) {
        if (alive()) reportError(err);
      } finally {
        if (alive()) setLoadingBranchDiff(false);
      }
    },
    [session.id, guard],
  );

  useEffect(() => {
    if (viewMode === "branch" && connected) void reloadBranchDiff(ignoreWs);
  }, [viewMode, ignoreWs, connected, reloadBranchDiff]);

  const openCommit = useCallback(
    async (sha: string, ws = ignoreWs, focusFile?: string) => {
      const alive = guard.begin("detail");
      guard.invalidate("fileDiff");
      setLoadingDetail(true);
      setLoadingFileDiff(false);
      setDetailFileDiffs({});
      setDetailFileErr(null);
      try {
        const d = ws
          ? await loadGitCommit(session.id, sha, undefined, true)
          : await loadGitCommit(session.id, sha);
        if (alive()) {
          setDetail(d);
          const matched = focusFile ? d.files.find((f) => f.path === focusFile)?.path : undefined;
          setDetailFile(matched ?? null);
          if (matched && d.truncated) {
            const fileAlive = guard.begin("fileDiff");
            setLoadingFileDiff(true);
            void (async () => {
              try {
                const res = ws
                  ? await loadGitCommit(session.id, sha, matched, true)
                  : await loadGitCommit(session.id, sha, matched);
                if (fileAlive()) {
                  setDetailFileDiffs((prev) => ({
                    ...prev,
                    [matched]: { diff: res.diff, truncated: res.truncated },
                  }));
                }
              } catch (err) {
                if (fileAlive()) {
                  reportError(err);
                  setDetailFileErr("加载该文件 Diff 失败，可再次点击重试");
                }
              } finally {
                if (fileAlive()) setLoadingFileDiff(false);
              }
            })();
          }
        }
      } catch (err) {
        if (alive()) reportError(err);
      } finally {
        if (alive()) setLoadingDetail(false);
      }
    },
    [guard, ignoreWs, session.id],
  );

  useEffect(() => {
    if (!gitCommitRequest || gitCommitRequest.sessionId !== session.id) return;
    clearGitCommitRequest(gitCommitRequest.tick);
    setDirtyDiff(null);
    setViewMode("history");
    void openCommit(gitCommitRequest.sha, ignoreWs, gitCommitRequest.filePath);
  }, [gitCommitRequest, session.id, ignoreWs, openCommit]);

  // 整次提交被截断时，点击具体文件按单文件单独拉取其 256 KB Diff，避免被前排大文件挤掉。
  const selectDetailFile = useCallback(
    (path: string | null) => {
      const next = path !== null && detailFile === path ? null : path;
      setDetailFile(next);
      const alive = guard.begin("fileDiff");
      setDetailFileErr(null);
      if (!next || !detail || !detail.truncated || detailFileDiffs[next]) {
        setLoadingFileDiff(false);
        return;
      }
      const sha = detail.sha;
      setLoadingFileDiff(true);
      void (async () => {
        try {
          const res = ignoreWs
            ? await loadGitCommit(session.id, sha, next, true)
            : await loadGitCommit(session.id, sha, next);
          if (alive()) {
            setDetailFileDiffs((prev) => ({
              ...prev,
              [next]: { diff: res.diff, truncated: res.truncated },
            }));
          }
        } catch (err) {
          if (alive()) {
            reportError(err);
            setDetailFileErr("加载该文件 Diff 失败，可再次点击重试");
          }
        } finally {
          if (alive()) setLoadingFileDiff(false);
        }
      })();
    },
    [detail, detailFile, detailFileDiffs, ignoreWs, session.id, guard],
  );

  const openDirtyDiff = async (file: GitStatusFile | null, ws = ignoreWs) => {
    const alive = guard.begin("detail");
    setLoadingDetail(true);
    try {
      const res = await loadGitDiff(session.id, file?.path ?? null, {
        scope: file ? (file.staged ? "staged" : "unstaged") : "head",
        pathInRepo: true,
        ignoreWhitespace: ws,
      });
      if (alive()) {
        setDirtyDiff({
          title: file ? `${file.staged ? "已暂存 · " : ""}${file.path}` : "全部未提交改动",
          path: file?.path ?? null,
          staged: Boolean(file?.staged),
          diff: res.diff,
          truncated: res.truncated,
        });
      }
    } catch (err) {
      if (alive()) reportError(err);
    } finally {
      if (alive()) setLoadingDetail(false);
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
      void openCommit(detail.sha, next, detailFile ?? undefined);
    }
  }, [ignoreWs, dirtyDiff, detail, detailFile]);

  const branchGroups = useMemo(() => buildBranchGroups(graph?.branches ?? []), [graph?.branches]);

  useEffect(() => {
    if (!active || (!dirtyDiff && !detail && viewMode !== "branch")) return;
    return registerBackHandler(() => {
      if (dirtyDiff) {
        closeDirtyDiff();
        return true;
      }
      if (detail) {
        closeDetail();
        return true;
      }
      if (viewMode === "branch") {
        setViewMode("history");
        return true;
      }
      return false;
    });
  }, [active, dirtyDiff, detail, viewMode, closeDirtyDiff, closeDetail]);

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
          repoPrefix={graph?.repo_prefix}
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
          repoPrefix={graph?.repo_prefix}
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
      <div hidden={showingSub} className={`${chrome.root} ${styles.gitRoot}`}>
        <div className={`${chrome.paneHeader} ${styles.gitHeader}`}>
          <div className={styles.branchSelect}>
            <SearchableSelect
              value={selectedBranch}
              groups={branchGroups}
              icon="branch"
              sheetTitle="切换分支"
              wide
              searchPlaceholder="搜索分支…"
              emptyText="没有匹配的分支"
              onChange={(v) => {
                guard.invalidate("detail");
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
          <IconButton
            title="刷新"
            onClick={() => {
              void reload(selectedBranch, searchText, limit);
              if (viewMode === "branch") void reloadBranchDiff(ignoreWs);
            }}
          >
            <Icon name="refresh" size={14} />
          </IconButton>
        </div>

        <GitModeBar
          viewMode={viewMode}
          ignoreWhitespace={ignoreWs}
          onSelectMode={setViewMode}
          onToggleIgnoreWhitespace={() => setIgnoreWs((v) => !v)}
        />

        {viewMode === "branch" ? (
          loadingBranchDiff ? (
            <div className={chrome.paneEmpty}>正在计算分支总改动…</div>
          ) : branchDiff ? (
            <GitDirtyDiffPane
              sessionId={session.id}
              title={
                branchDiff.base_ref
                  ? `${branchDiff.base_ref}...${branchDiff.current_branch ?? "HEAD"}`
                  : "分支总改动"
              }
              path={null}
              repoPrefix={graph?.repo_prefix}
              diff={branchDiff.diff}
              truncated={branchDiff.truncated}
              ignoreWhitespace={ignoreWs}
              hideIgnoreWhitespace
              onToggleIgnoreWhitespace={() => setIgnoreWs((v) => !v)}
              onClose={() => setViewMode("history")}
              note={branchDiff.note}
            />
          ) : (
            <div className={chrome.paneEmpty}>暂无分支改动数据</div>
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

            <div className={`${chrome.paneList} ${styles.list}`}>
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
                        <span className={layout.truncateFlex}>{f.path}</span>
                        {f.staged ? <Tag accent>暂存</Tag> : null}
                      </button>
                      <IconButton
                        title="在文件面板打开"
                        onClick={() =>
                          openWorkspaceFile(
                            session.id,
                            repoPathToWorkspacePath(f.path, graph?.repo_prefix),
                          )
                        }
                      >
                        <Icon name="external" size={12} />
                      </IconButton>
                    </div>
                  ))}
                </div>
              ) : null}

              {loadingDetail ? <div className={chrome.paneEmpty}>正在加载…</div> : null}
              {loading && !graph ? (
                <div className={chrome.paneEmpty}>正在读取 Git…</div>
              ) : rows.length === 0 ? (
                <div className={chrome.paneEmpty}>暂无提交记录</div>
              ) : (
                <div className={styles.commitCard}>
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
                </div>
              )}
            </div>
          </>
        )}
      </div>
    </>
  );
}
