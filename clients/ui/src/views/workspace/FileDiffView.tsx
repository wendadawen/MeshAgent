// 单文件预览内嵌 Git Diff 视图：支持忽略空白（-w）、双栏行号选行引用与行内批注暂存回流。

import { memo, useCallback, useEffect, useState } from "react";
import { DiffLines, type DiffLineClickInfo } from "../../components/DiffLines";
import { errorText, toError } from "../../state/errors";
import { nextLineSelection, type LineSelection } from "../../state/reviewAnnotations";
import { useMesh } from "../../state/store";
import { loadGitDiff } from "../../state/workspace";
import { useHubSlotGuard } from "../hooks";
import { IgnoreWsToggle } from "./GitHeaderExtras";
import { ReviewBatchDock, ReviewSelectionBar } from "./ReviewQuoteBar";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

interface DiffState {
  loading: boolean;
  diff: string;
  truncated: boolean;
  staged: boolean;
  error: string | null;
}

export const FileDiffView = memo(function FileDiffView(props: {
  sessionId: string;
  path: string;
  preferStaged: boolean;
  refreshTick: number;
}) {
  const { sessionId, path, preferStaged, refreshTick } = props;
  const hubId = useMesh((s) => s.hubId);
  const [ignoreWs, setIgnoreWs] = useState(false);
  const [selection, setSelection] = useState<LineSelection | null>(null);
  const [state, setState] = useState<DiffState>({
    loading: true,
    diff: "",
    truncated: false,
    staged: preferStaged,
    error: null,
  });
  const guard = useHubSlotGuard<"diff">(hubId);

  useEffect(() => {
    setSelection(null);
  }, [path, ignoreWs, refreshTick]);

  useEffect(() => {
    const valid = guard.begin("diff");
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
        setState({ loading: false, diff: res.diff, truncated: res.truncated, staged, error: null });
      } catch (err) {
        if (!valid()) return;
        setState({
          loading: false,
          diff: "",
          truncated: false,
          staged: preferStaged,
          error: errorText(toError(err)),
        });
      }
    })();

    return () => guard.invalidate("diff");
  }, [guard, hubId, sessionId, path, preferStaged, ignoreWs, refreshTick]);

  const handleLineClick = useCallback((info: DiffLineClickInfo) => {
    setSelection((prev) => nextLineSelection(prev, info.filePath, info.line, info.shiftKey));
  }, []);

  if (state.loading) {
    return <div className={chrome.paneEmpty}>正在加载 Diff…</div>;
  }
  if (state.error) {
    return <div className={chrome.paneEmpty}>加载 Diff 失败：{state.error}</div>;
  }

  return (
    <div className={chrome.paneFlex}>
      <div className={styles.diffMeta}>
        <span>{state.staged ? "已暂存变更" : "工作区变更"}</span>
        {state.truncated ? <span className={chrome.miniChip}>已截断</span> : null}
        <IgnoreWsToggle active={ignoreWs} onToggle={() => setIgnoreWs((v) => !v)} />
      </div>
      {selection ? (
        <ReviewSelectionBar
          sessionId={sessionId}
          selection={selection}
          onClear={() => setSelection(null)}
        />
      ) : null}
      {!state.diff.trim() ? (
        <div className={chrome.paneEmpty}>{ignoreWs ? "忽略空白后暂无差异" : "暂无文本差异"}</div>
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
