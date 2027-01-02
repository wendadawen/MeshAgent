// 单文件预览内嵌 Git Diff 视图：支持智能切换工作区/已暂存/全部(HEAD)、已提交回合精确回看与一键跳 Git 提交详情。

import { memo, useCallback, useEffect, useMemo, useState } from "react";
import { DiffLines } from "../../components/DiffLines";
import { parseUnifiedDiff } from "../../components/diffParser";
import { Button } from "../../components/controls";
import { errorText, toError } from "../../state/errors";
import { isAbsoluteFilePath } from "../../state/linkRouter";
import { useMesh } from "../../state/store";
import type { GitDiffCommitRef, GitDiffScope, GitDiffSource } from "../../state/types";
import { openWorkspaceCommit } from "../../state/ui";
import { loadGitDiff, readWorkspaceLines, type FileVersion } from "../../state/workspace";
import { useHubSlotGuard } from "../hooks";
import { LoadingSpin } from "./fileReviewHelpers";
import diffStyles from "./FileDiffView.module.css";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

interface DiffState {
  loaded: boolean;
  loading: boolean;
  diff: string;
  truncated: boolean;
  source: GitDiffSource;
  hasUnstaged: boolean;
  hasStaged: boolean;
  commit?: GitDiffCommitRef;
  fromTurnFallback: boolean;
  error: string | null;
}

const SCOPE_OPTIONS: ReadonlyArray<{ scope: GitDiffScope; label: string }> = [
  { scope: "head", label: "全部" },
  { scope: "unstaged", label: "工作区" },
  { scope: "staged", label: "已暂存" },
];

function sourceLabel(state: DiffState): string {
  if (state.fromTurnFallback) return "本轮修改差异";
  switch (state.source) {
    case "head":
      return "全部未提交";
    case "staged":
      return "已暂存变更";
    case "unstaged":
      return "工作区变更";
    case "turn_commit":
      return state.commit && state.commit.commit_count > 1
        ? `本轮提交 (${state.commit.commit_count} 笔)`
        : "本轮提交";
    case "last_commit":
      return "最近提交";
    default:
      return "暂无差异";
  }
}

export const FileDiffView = memo(function FileDiffView(props: {
  sessionId: string;
  path: string;
  gitPath?: string;
  pathInRepo?: boolean;
  preferStaged?: boolean;
  deleted?: boolean;
  turnReview?: boolean;
  gitBaseSha?: string;
  gitHeadSha?: string;
  fallbackDiff?: string;
  autoOpened?: boolean;
  layout?: "unified" | "split";
  searchOpen?: boolean;
  onSearchOpenChange?: (open: boolean) => void;
  searchFocusTick?: number;
  onEmptyAutoFallback?: () => void;
  onSwitchToSource?: () => void;
  onDiffStatsChange?: (stats: { added: number; removed: number } | null) => void;
  refreshTick: number;
}) {
  const {
    sessionId,
    path,
    gitPath,
    pathInRepo = false,
    preferStaged = false,
    deleted = false,
    gitBaseSha,
    gitHeadSha,
    fallbackDiff,
    autoOpened = false,
    layout,
    searchOpen,
    onSearchOpenChange,
    searchFocusTick,
    onEmptyAutoFallback,
    onSwitchToSource,
    onDiffStatsChange,
    refreshTick,
  } = props;
  const workspacePath = path;
  const gitQueryPath = gitPath ?? path;
  const queryInRepo = pathInRepo || Boolean(gitPath);
  const hubId = useMesh((s) => s.hubId);
  const scopeKey = `${workspacePath}\0${gitQueryPath}\0${gitBaseSha ?? ""}\0${gitHeadSha ?? ""}`;
  const [scopeState, setScopeState] = useState<{ key: string; scope: GitDiffScope }>({
    key: scopeKey,
    scope: "auto",
  });
  const scopeMode: GitDiffScope = props.turnReview
    ? "turn"
    : scopeState.key === scopeKey
      ? scopeState.scope
      : "auto";
  const setScopeMode = useCallback(
    (next: GitDiffScope) => setScopeState({ key: scopeKey, scope: next }),
    [scopeKey],
  );
  const [retryTick, setRetryTick] = useState(0);
  const [state, setState] = useState<DiffState>({
    loaded: false,
    loading: true,
    diff: "",
    truncated: false,
    source: preferStaged ? "staged" : "unstaged",
    hasUnstaged: false,
    hasStaged: false,
    fromTurnFallback: false,
    error: null,
  });
  const guard = useHubSlotGuard<"diff">(hubId);

  useEffect(() => {
    const valid = guard.begin("diff");
    // 项目外绝对路径不在当前项目 Git 仓库内：直接展示本轮捕获的工具 Diff，无 Diff 时平滑回退源码。
    if (
      isAbsoluteFilePath(workspacePath) ||
      (scopeMode === "turn" && (!gitHeadSha || !gitBaseSha))
    ) {
      if (fallbackDiff?.trim()) {
        setState({
          loaded: true,
          loading: false,
          diff: fallbackDiff,
          truncated: false,
          source: "empty",
          hasUnstaged: false,
          hasStaged: false,
          fromTurnFallback: true,
          error: null,
        });
      } else if (scopeMode !== "turn" && !deleted && autoOpened && onEmptyAutoFallback) {
        onEmptyAutoFallback();
      } else {
        setState({
          loaded: true,
          loading: false,
          diff: "",
          truncated: false,
          source: "empty",
          hasUnstaged: false,
          hasStaged: false,
          fromTurnFallback: false,
          error: null,
        });
      }
      return () => guard.invalidate("diff");
    }

    setState({
      loaded: false,
      loading: true,
      diff: "",
      truncated: false,
      source: preferStaged ? "staged" : "unstaged",
      hasUnstaged: false,
      hasStaged: false,
      fromTurnFallback: false,
      error: null,
    });
    void (async () => {
      try {
        const res = await loadGitDiff(sessionId, gitQueryPath, {
          scope: scopeMode,
          pathInRepo: queryInRepo,
          baseSha: gitBaseSha,
          headSha: gitHeadSha,
        });
        if (!valid()) return;
        const liveDiff = res.diff.trim() ? res.diff : "";
        const isCommitOrDirty = res.source !== "empty";
        const useFallback = !liveDiff && !isCommitOrDirty && Boolean(fallbackDiff?.trim());
        const finalDiff = useFallback ? (fallbackDiff ?? "") : res.diff;
        if (
          !finalDiff.trim() &&
          scopeMode !== "turn" &&
          !deleted &&
          autoOpened &&
          !isCommitOrDirty
        ) {
          onEmptyAutoFallback?.();
          return;
        }
        setState({
          loaded: true,
          loading: false,
          diff: finalDiff,
          truncated: useFallback ? false : res.truncated,
          source: res.source,
          hasUnstaged: res.has_unstaged,
          hasStaged: res.has_staged,
          commit: res.commit,
          fromTurnFallback: useFallback,
          error: null,
        });
      } catch (err) {
        if (!valid()) return;
        if (fallbackDiff?.trim()) {
          setState({
            loaded: true,
            loading: false,
            diff: fallbackDiff,
            truncated: false,
            source: "empty",
            hasUnstaged: false,
            hasStaged: false,
            fromTurnFallback: true,
            error: null,
          });
          return;
        }
        setState({
          loaded: true,
          loading: false,
          diff: "",
          truncated: false,
          source: "empty",
          hasUnstaged: false,
          hasStaged: false,
          fromTurnFallback: false,
          error: errorText(toError(err)),
        });
      }
    })();

    return () => guard.invalidate("diff");
  }, [
    guard,
    hubId,
    sessionId,
    workspacePath,
    gitQueryPath,
    queryInRepo,
    deleted,
    gitBaseSha,
    gitHeadSha,
    scopeMode,
    fallbackDiff,
    autoOpened,
    onEmptyAutoFallback,
    refreshTick,
    retryTick,
  ]);

  const diffStats = useMemo(() => {
    if (!state.loaded || state.error || !state.diff.trim()) return null;
    let added = 0;
    let removed = 0;
    for (const block of parseUnifiedDiff(state.diff, workspacePath)) {
      added += block.added;
      removed += block.removed;
    }
    return added > 0 || removed > 0 ? { added, removed } : null;
  }, [state.loaded, state.error, state.diff, workspacePath]);

  useEffect(() => {
    onDiffStatsChange?.(diffStats);
  }, [diffStats, onDiffStatsChange]);

  useEffect(() => () => onDiffStatsChange?.(null), [onDiffStatsChange]);

  const readSource = useMemo(() => {
    if (deleted) return undefined;
    const version: FileVersion = state.commit
      ? { path: gitQueryPath, rev: state.commit.sha, pathInRepo: queryInRepo }
      : state.source === "staged"
        ? { path: gitQueryPath, rev: "", pathInRepo: queryInRepo }
        : { path: workspacePath };
    return (start: number) => readWorkspaceLines(sessionId, version, start);
  }, [deleted, sessionId, state.commit, state.source, gitQueryPath, queryInRepo, workspacePath]);

  if (state.loading && (!state.loaded || !state.diff.trim())) {
    return <LoadingSpin />;
  }

  const showDualScope = state.hasUnstaged && state.hasStaged && !state.fromTurnFallback;
  const activeScope: GitDiffScope =
    scopeMode === "auto"
      ? state.source === "staged"
        ? "staged"
        : state.source === "unstaged"
          ? "unstaged"
          : "head"
      : scopeMode;
  const commit = state.commit;
  const commitRange = commit?.base_short_sha
    ? `${commit.base_short_sha}..${commit.short_sha}`
    : commit?.short_sha;
  // 仅在确有上下文或范围可切换时才展示精简次级条，常态单侧工作区 Diff 零多余按钮条。
  const showMetaBar =
    showDualScope ||
    state.source === "staged" ||
    Boolean(commit) ||
    state.fromTurnFallback ||
    state.truncated;

  return (
    <div className={chrome.paneFlex}>
      {showMetaBar ? (
        <div className={diffStyles.metaBar}>
          <div className={diffStyles.metaLeft}>
            <span className={diffStyles.metaLabel}>
              {sourceLabel(state)}
              {state.loading ? " · 更新中…" : ""}
            </span>
            {commit && commitRange ? (
              <>
                <span className={diffStyles.commitSha}>{commitRange}</span>
                <span className={diffStyles.commitMsg} title={commit.message}>
                  {commit.message}
                </span>
              </>
            ) : null}
            {state.truncated ? <span className={chrome.miniChip}>已截断</span> : null}
          </div>
          <div className={diffStyles.metaRight}>
            {showDualScope ? (
              <div className={diffStyles.scopeSeg} role="group" aria-label="切换差异范围">
                {SCOPE_OPTIONS.map((opt) => (
                  <button
                    key={opt.scope}
                    type="button"
                    aria-pressed={activeScope === opt.scope}
                    className={
                      activeScope === opt.scope
                        ? `${diffStyles.scopeBtn} ${diffStyles.scopeBtnOn}`
                        : diffStyles.scopeBtn
                    }
                    onClick={() => setScopeMode(opt.scope)}
                  >
                    {opt.label}
                  </button>
                ))}
              </div>
            ) : null}
            {commit ? (
              <Button
                size="xs"
                variant="ghost"
                onClick={() => openWorkspaceCommit(sessionId, commit.sha, gitQueryPath)}
              >
                查看提交
              </Button>
            ) : null}
          </div>
        </div>
      ) : null}
      {state.error ? (
        <div className={chrome.paneEmpty}>
          <div>加载 Diff 失败：{state.error}</div>
          <div className={styles.diffEmptyActs}>
            <Button size="xs" onClick={() => setRetryTick((t) => t + 1)}>
              重新加载
            </Button>
            {!deleted && onSwitchToSource ? (
              <Button size="xs" onClick={onSwitchToSource}>
                查看源码
              </Button>
            ) : null}
          </div>
        </div>
      ) : !state.diff.trim() ? (
        <div className={chrome.paneEmpty}>
          <div>{deleted ? "暂无差异记录" : "暂无差异"}</div>
          <div className={styles.diffEmptyActs}>
            {!deleted && onSwitchToSource ? (
              <Button size="xs" onClick={onSwitchToSource}>
                查看源码
              </Button>
            ) : null}
            <Button size="xs" onClick={() => setRetryTick((t) => t + 1)}>
              重试
            </Button>
          </div>
        </div>
      ) : (
        <DiffLines
          key={`${workspacePath}\0${state.source}\0${state.commit?.sha ?? ""}`}
          diff={state.diff}
          variant="pane"
          filePath={workspacePath}
          collapsibleFiles={false}
          layout={layout}
          readSource={readSource}
          truncated={state.truncated}
          searchOpen={searchOpen}
          onSearchOpenChange={onSearchOpenChange}
          searchFocusTick={searchFocusTick}
        />
      )}
    </div>
  );
});
