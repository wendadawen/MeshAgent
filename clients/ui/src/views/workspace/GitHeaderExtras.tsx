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
      <button
        type="button"
        className={
          viewMode === "history" ? `${styles.modeBtn} ${styles.modeBtnOn}` : styles.modeBtn
        }
        onClick={() => props.onSelectMode("history")}
      >
        工作区与历史
      </button>
      <button
        type="button"
        className={viewMode === "branch" ? `${styles.modeBtn} ${styles.modeBtnOn}` : styles.modeBtn}
        onClick={() => props.onSelectMode("branch")}
      >
        分支总改动
      </button>
      <span className={styles.modeSpacer} />
      <IgnoreWsToggle active={ignoreWhitespace} onToggle={props.onToggleIgnoreWhitespace} />
      <Button size="xs" onClick={props.onOpenWorktree}>
        Worktree
      </Button>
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
      <Icon name="alert" size={13} />
      <span className={styles.concurrentText}>
        另有 {props.count} 个会话正在同一仓库工作，如需隔离可为本会话创建独立 Worktree
      </span>
      <Button size="xs" onClick={props.onCreateWorktree}>
        创建 Worktree
      </Button>
    </div>
  );
});
