// 单文件预览内嵌 Git Diff 视图：按 Hub/会话/路径隔离加载有界差异，自动在未暂存与已暂存间回退。

import { memo, useEffect, useRef, useState } from "react";
import { DiffLines } from "../../components/DiffLines";
import { currentHubEpoch, isHubEpoch } from "../../state/connection";
import { errorText, toError } from "../../state/errors";
import { useMesh } from "../../state/store";
import { loadGitDiff } from "../../state/workspace";
import styles from "./FilesTab.module.css";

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
  const [state, setState] = useState<DiffState>({
    loading: true,
    diff: "",
    truncated: false,
    staged: preferStaged,
    error: null,
  });
  const reqRef = useRef(0);

  useEffect(() => {
    let alive = true;
    const epoch = currentHubEpoch();
    const seq = (reqRef.current += 1);
    const valid = () =>
      alive && isHubEpoch(epoch) && useMesh.getState().hubId === hubId && reqRef.current === seq;

    setState((prev) => ({ ...prev, loading: true, error: null }));
    void (async () => {
      try {
        let staged = preferStaged;
        let res = await loadGitDiff(sessionId, path, staged);
        if (!valid()) return;
        if (!res.diff.trim()) {
          const fallback = await loadGitDiff(sessionId, path, !staged);
          if (!valid()) return;
          if (fallback.diff.trim()) {
            staged = !staged;
            res = fallback;
          }
        }
        setState({
          loading: false,
          diff: res.diff,
          truncated: res.truncated,
          staged,
          error: null,
        });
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

    return () => {
      alive = false;
      reqRef.current += 1;
    };
  }, [hubId, sessionId, path, preferStaged, refreshTick]);

  if (state.loading) {
    return <div className={styles.empty}>正在加载 Diff…</div>;
  }
  if (state.error) {
    return <div className={styles.empty}>加载 Diff 失败：{state.error}</div>;
  }
  if (!state.diff.trim()) {
    return <div className={styles.empty}>暂无文本差异</div>;
  }

  return (
    <div className={styles.diffWrap}>
      <div className={styles.diffMeta}>
        <span>{state.staged ? "已暂存变更" : "工作区变更"}</span>
        {state.truncated ? <span className={styles.truncChip}>已截断</span> : null}
      </div>
      <DiffLines diff={state.diff} variant="pane" />
    </div>
  );
});
