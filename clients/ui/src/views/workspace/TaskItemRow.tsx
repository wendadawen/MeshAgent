// 后台任务单行展示卡片（从 TasksTab.tsx 拆出保持单文件精简）：状态点、归属标记、日志展开与二次确认停止。

import { memo } from "react";
import type { BgTaskInfo } from "../../state/types";
import { TaskLog } from "./TaskLog";
import { bgTimingText } from "./taskHelpers";
import styles from "./TasksTab.module.css";

export type OwnedBgTask = BgTaskInfo & { owner: string; key: string };

function bgStatusMeta(task: BgTaskInfo): {
  label: string;
  dotCls: string | undefined;
  err?: boolean;
} {
  if (task.status === "running") {
    return task.kind === "timer"
      ? { label: "定时中", dotCls: styles.dotTimer }
      : { label: "运行中", dotCls: styles.dotRunning };
  }
  if (task.status === "completed") return { label: "已完成", dotCls: styles.dotDone };
  if (task.status === "failed") return { label: "失败", dotCls: styles.dotFailed, err: true };
  return { label: "已停止", dotCls: styles.dotStopped };
}

export const TaskItemRow = memo(function TaskItemRow(props: {
  task: OwnedBgTask;
  now: number;
  active: boolean;
  connected: boolean;
  readOnly?: boolean;
  ownerLabel: string | null;
  logOpen: boolean;
  logSyncTick: number;
  confirmArmed: boolean;
  stopBusy: boolean;
  onToggleLog: (taskKey: string) => void;
  onStopClick: (task: OwnedBgTask) => void;
}) {
  const {
    task,
    now,
    active,
    connected,
    readOnly = false,
    ownerLabel,
    logOpen,
    logSyncTick,
    confirmArmed,
    stopBusy,
    onToggleLog,
    onStopClick,
  } = props;
  const status = bgStatusMeta(task);
  const isRunning = task.status === "running";
  const stopLabel = task.kind === "timer" ? "取消" : "停止";

  return (
    <div className={styles.taskItem}>
      <div className={styles.taskRow}>
        <span
          className={[styles.dot, status.dotCls].filter(Boolean).join(" ")}
          aria-hidden="true"
        />
        <span className={styles.taskName} title={task.command}>
          {task.name}
        </span>
        <span className={styles.taskTime}>{bgTimingText(task, now)}</span>
        <div className={styles.actions}>
          {task.kind === "command" ? (
            <button
              type="button"
              className={logOpen ? `${styles.actionBtn} ${styles.actionBtnOn}` : styles.actionBtn}
              disabled={!connected}
              onClick={() => onToggleLog(task.key)}
            >
              {logOpen ? "收起" : "日志"}
            </button>
          ) : null}
          {isRunning ? (
            <button
              type="button"
              className={
                confirmArmed ? `${styles.actionBtn} ${styles.actionDanger}` : styles.actionBtn
              }
              disabled={!connected || readOnly || stopBusy}
              onClick={() => onStopClick(task)}
            >
              {stopBusy ? "处理中…" : confirmArmed ? `确认${stopLabel}` : stopLabel}
            </button>
          ) : null}
        </div>
      </div>
      <div className={styles.taskSub}>
        {ownerLabel ? <span className={styles.owner}>{ownerLabel}</span> : null}
        <span className={status.err ? styles.statusErr : styles.statusText}>{status.label}</span>
        {task.exit_code !== null && task.exit_code !== 0 ? (
          <span className={styles.statusErr}>退出 {task.exit_code}</span>
        ) : null}
        <span className={styles.cmdSnippet} title={task.command}>
          {task.command}
        </span>
      </div>
      {logOpen ? <TaskLog task={task} active={active} syncTick={logSyncTick} /> : null}
    </div>
  );
});
