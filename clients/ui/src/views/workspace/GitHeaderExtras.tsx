// Git 面板模式切换栏（工作区与历史 / 分支总改动 / -w / Worktree）与同仓库并发提示条。

import { memo } from "react";
import { Icon } from "../../components/Icon";
import { Button } from "../../components/controls";
import styles from "./GitTab.module.css";

export const IgnoreWsToggle = memo(function IgnoreWsToggle(props: {
  active: boolean;
  onToggle: () => void;
}) {
  return (
    <Button
      size="xs"
      variant={props.active ? "primary" : "ghost"}
      aria-pressed={props.active}
      onClick={props.onToggle}
    >
      忽略空白
    </Button>
  );
});

export const GitModeBar = memo(function GitModeBar(props: {
  viewMode: "history" | "branch";
  ignoreWhitespace: boolean;
  onSelectMode: (mode: "history" | "branch") => void;
  onToggleIgnoreWhitespace: () => void;
  onOpenWorktree: () => void;
}) {
  const { viewMode, ignoreWhitespace } = props;
  return (
    <div className={styles.modeBar}>
      <div className={styles.modeSeg}>
        <button
          type="button"
          aria-label="工作区与历史"
          aria-pressed={viewMode === "history"}
          className={
            viewMode === "history" ? `${styles.modeBtn} ${styles.modeBtnOn}` : styles.modeBtn
          }
          onClick={() => props.onSelectMode("history")}
        >
          <span className={styles.modeFull} aria-hidden="true">
            工作区与历史
          </span>
          <span className={styles.modeShort} aria-hidden="true">
            历史
          </span>
        </button>
        <button
          type="button"
          aria-label="分支总改动"
          aria-pressed={viewMode === "branch"}
          className={
            viewMode === "branch" ? `${styles.modeBtn} ${styles.modeBtnOn}` : styles.modeBtn
          }
          onClick={() => props.onSelectMode("branch")}
        >
          <span className={styles.modeFull} aria-hidden="true">
            分支总改动
          </span>
          <span className={styles.modeShort} aria-hidden="true">
            分支改动
          </span>
        </button>
      </div>
      <span className={styles.modeSpacer} />
      <div className={styles.modeActions}>
        <IgnoreWsToggle active={ignoreWhitespace} onToggle={props.onToggleIgnoreWhitespace} />
        <Button size="xs" onClick={props.onOpenWorktree}>
          Worktree
        </Button>
      </div>
    </div>
  );
});

export const ConcurrentRepoBanner = memo(function ConcurrentRepoBanner(props: {
  count: number;
  onCreateWorktree: () => void;
}) {
  if (props.count <= 0) return null;
  return (
    <div className={styles.concurrentBanner} role="status">
      <Icon name="alert" size={13} className={styles.concurrentIcon} />
      <span className={styles.concurrentText}>
        另有 {props.count} 个会话正在同一仓库工作
        <span className={styles.concurrentHint}>，如需隔离可为本会话创建独立 Worktree</span>
      </span>
      <button type="button" className={styles.concurrentAction} onClick={props.onCreateWorktree}>
        <span>建 Worktree</span>
        <Icon name="chevR" size={12} />
      </button>
    </div>
  );
});
