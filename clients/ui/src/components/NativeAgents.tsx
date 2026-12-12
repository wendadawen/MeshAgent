import { memo, useState } from "react";
import type { NativeAgentProgress, NativeAgentStatus } from "../protocol";
import { Icon } from "./Icon";
import styles from "./NativeAgents.module.css";

const labels: Record<NativeAgentStatus, string> = {
  starting: "启动中",
  running: "运行中",
  completed: "已完成",
  interrupted: "已中断",
  failed: "失败",
  closed: "已关闭",
  unknown: "状态未知",
};

function statusLabel(status: NativeAgentStatus, live: boolean) {
  return !live && (status === "starting" || status === "running")
    ? `当时${labels[status]}`
    : labels[status];
}

export const NativeAgents = memo(function NativeAgents({
  agents,
  live,
}: {
  agents: NativeAgentProgress[];
  live: boolean;
}) {
  const [open, setOpen] = useState(false);
  const counts: Record<NativeAgentStatus, number> = {
    starting: 0,
    running: 0,
    completed: 0,
    interrupted: 0,
    failed: 0,
    closed: 0,
    unknown: 0,
  };
  for (const agent of agents) counts[agent.status] += 1;
  const abnormal = counts.failed + counts.interrupted;
  return (
    <div className={styles.panel}>
      <button
        type="button"
        className={styles.summary}
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        <span className={styles.title}>
          <Icon name={open ? "chevD" : "chevR"} size={14} />
          原生子代理 {agents.length}
          {!live && <span className={styles.meta}>最后上报</span>}
        </span>
        <span className={styles.counts}>
          <span className={live && counts.running ? styles.active : undefined}>
            {statusLabel("running", live)} {counts.running}
          </span>
          <span>已完成 {counts.completed}</span>
          <span className={abnormal ? styles.error : undefined}>异常 {abnormal}</span>
          {counts.starting > 0 && (
            <span>
              {statusLabel("starting", live)} {counts.starting}
            </span>
          )}
          {counts.closed > 0 && <span>已关闭 {counts.closed}</span>}
          {counts.unknown > 0 && <span>状态未知 {counts.unknown}</span>}
        </span>
      </button>
      {open && (
        <ol className={styles.list} aria-label={live ? "最近上报的任务状态" : "最后上报的任务状态"}>
          {agents.map((agent) => (
            <li key={agent.id}>
              <div className={styles.row}>
                <span className={styles.task}>{agent.task?.trim() || "任务未上报"}</span>
                <span data-status={agent.status}>{statusLabel(agent.status, live)}</span>
              </div>
              <div className={styles.meta}>{agent.model?.trim() || "模型未上报"}</div>
            </li>
          ))}
        </ol>
      )}
    </div>
  );
});
