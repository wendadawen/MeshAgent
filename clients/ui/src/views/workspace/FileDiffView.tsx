// 单文件预览内嵌 Git Diff 视图：支持忽略空白（-w）、原地无闪烁刷新、双栏行号选行引用与行内批注暂存回流。

import { memo, useCallback, useEffect, useState } from "react";
import { DiffLines, type DiffLineClickInfo } from "../../components/DiffLines";
import { Button } from "../../components/controls";
import { errorText, toError } from "../../state/errors";
import { isAbsoluteFilePath } from "../../state/linkRouter";
import { nextLineSelection, type LineSelection } from "../../state/reviewAnnotations";
import { useMesh } from "../../state/store";
import { loadGitDiff } from "../../state/workspace";
import { useHubSlotGuard } from "../hooks";
import { IgnoreWsToggle } from "./GitHeaderExtras";
import { ReviewBatchDock, ReviewSelectionBar } from "./ReviewQuoteBar";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

interface DiffState {
  loaded: boolean;
  loading: boolean;
  diff: string;
  truncated: boolean;
  staged: boolean;
  fromTurnFallback: boolean;
  error: string | null;
}

export const FileDiffView = memo(function FileDiffView(props: {
  sessionId: string;
  path: string;
  preferStaged: boolean;
  fallbackDiff?: string;
  autoOpened?: boolean;
  onEmptyAutoFallback?: () => void;
  onSwitchToSource?: () => void;
  refreshTick: number;
}) {
  const {
    sessionId,
    path,
    preferStaged,
    fallbackDiff,
    autoOpened = false,
    onEmptyAutoFallback,
    onSwitchToSource,
    refreshTick,
  } = props;
  const hubId = useMesh((s) => s.hubId);
  const [ignoreWs, setIgnoreWs] = useState(false);
  const [retryTick, setRetryTick] = useState(0);
  const [selection, setSelection] = useState<LineSelection | null>(null);
  const [state, setState] = useState<DiffState>({
    loaded: false,
    loading: true,
    diff: "",
    truncated: false,
    staged: preferStaged,
    fromTurnFallback: false,
    error: null,
  });
  const guard = useHubSlotGuard<"diff">(hubId);

  useEffect(() => {
    setSelection(null);
  }, [path, ignoreWs, refreshTick, retryTick]);

  useEffect(() => {
    const valid = guard.begin("diff");
    // 项目外绝对路径不在当前项目 Git 仓库内：直接展示本轮捕获的工具 Diff，无 Diff 时平滑回退源码。
    if (isAbsoluteFilePath(path)) {
      if (fallbackDiff?.trim()) {
        setState({
          loaded: true,
          loading: false,
          diff: fallbackDiff,
          truncated: false,
          staged: preferStaged,
          fromTurnFallback: true,
          error: null,
        });
      } else if (autoOpened && onEmptyAutoFallback) {
        onEmptyAutoFallback();
      } else {
        setState({
          loaded: true,
          loading: false,
          diff: "",
          truncated: false,
          staged: preferStaged,
          fromTurnFallback: false,
          error: null,
        });
      }
      return () => guard.invalidate("diff");
    }
    setState((prev) => ({ ...prev, loading: true, error: null }));
    void (async () => {
      try {
        let staged = preferStaged;
        let res = ignoreWs
          ? await loadGitDiff(sessionId, path, staged, true)
          : await loadGitDiff(sessionId, path, staged);
        if (!valid()) return;
        if (!res.diff.trim()) {
          const fallback = ignoreWs
            ? await loadGitDiff(sessionId, path, !staged, true)
            : await loadGitDiff(sessionId, path, !staged);
          if (!valid()) return;
          if (fallback.diff.trim()) {
            staged = !staged;
            res = fallback;
          }
        }
        const liveDiff = res.diff.trim() ? res.diff : "";
        const useFallback = !liveDiff && !ignoreWs && Boolean(fallbackDiff?.trim());
        const finalDiff = useFallback ? (fallbackDiff ?? "") : res.diff;
        // 从对话变更卡直达 Diff 但工作区确实无未提交差异时，平滑退回源码预览并给出轻提示，避免困在空白页。
        if (!finalDiff.trim() && autoOpened && !ignoreWs && onEmptyAutoFallback) {
          onEmptyAutoFallback();
          return;
        }
        setState({
          loaded: true,
          loading: false,
          diff: finalDiff,
          truncated: useFallback ? false : res.truncated,
          staged,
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
            staged: preferStaged,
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
          staged: preferStaged,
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
    path,
    preferStaged,
    fallbackDiff,
    autoOpened,
    onEmptyAutoFallback,
    ignoreWs,
    refreshTick,
    retryTick,
  ]);

  const handleLineClick = useCallback((info: DiffLineClickInfo) => {
    setSelection((prev) => nextLineSelection(prev, info.filePath, info.line, info.shiftKey));
  }, []);

  if (!state.loaded && state.loading) {
    return <div className={chrome.paneEmpty}>正在加载 Diff…</div>;
  }

  return (
    <div className={chrome.paneFlex}>
      <div className={styles.diffMeta}>
        <span>
          {state.fromTurnFallback ? "本轮修改差异" : state.staged ? "已暂存变更" : "工作区变更"}
          {state.loading ? " · 更新中…" : ""}
        </span>
        {state.truncated ? <span className={chrome.miniChip}>已截断</span> : null}
        <IgnoreWsToggle
          active={ignoreWs}
          disabled={state.loading}
          onToggle={() => setIgnoreWs((v) => !v)}
        />
      </div>
      {selection ? (
        <ReviewSelectionBar
          sessionId={sessionId}
          selection={selection}
          onClear={() => setSelection(null)}
        />
      ) : null}
      {state.error ? (
        <div className={chrome.paneEmpty}>
          <div>加载 Diff 失败：{state.error}</div>
          <div className={styles.diffEmptyActs}>
            <Button size="xs" onClick={() => setRetryTick((t) => t + 1)}>
              重新加载
            </Button>
            {onSwitchToSource ? (
              <Button size="xs" onClick={onSwitchToSource}>
                查看源码
              </Button>
            ) : null}
          </div>
        </div>
      ) : !state.diff.trim() ? (
        <div className={chrome.paneEmpty}>
          <div>{ignoreWs ? "忽略空白后暂无差异" : "工作区暂无未提交文本差异"}</div>
          <div className={styles.diffEmptyActs}>
            {onSwitchToSource ? (
              <Button size="xs" variant="primary" onClick={onSwitchToSource}>
                查看源码
              </Button>
            ) : null}
            <Button size="xs" onClick={() => setRetryTick((t) => t + 1)}>
              重新加载
            </Button>
          </div>
        </div>
      ) : (
        <DiffLines
          diff={state.diff}
          variant="pane"
          filePath={path}
          selectable
          selectedRange={
            selection
              ? {
                  filePath: selection.path,
                  startLine: selection.startLine,
                  endLine: selection.endLine,
                }
              : null
          }
          onLineClick={handleLineClick}
        />
      )}
      <ReviewBatchDock sessionId={sessionId} />
    </div>
  );
});
