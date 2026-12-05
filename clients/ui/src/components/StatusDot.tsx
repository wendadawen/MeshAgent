// 连接与会话状态指示点。

import styles from "./StatusDot.module.css";

export type StatusTone = "online" | "running" | "approval" | "error" | "offline";

const LABEL: Record<StatusTone, string> = {
  online: "在线",
  running: "运行中",
  approval: "待审批",
  error: "报错",
  offline: "断开",
};

export function StatusDot(props: { tone: StatusTone }) {
  return <span className={`${styles.dot} ${styles[props.tone]}`} role="img" aria-label={LABEL[props.tone]} title={LABEL[props.tone]} />;
}
