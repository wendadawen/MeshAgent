// 纯展示状态点：空闲、运行中呼吸、待审批/提问脉冲、未读蓝点、异常红与在线绿。

import styles from "./StatusDot.module.css";

export type StatusTone =
  | "online"
  | "idle"
  | "running"
  | "approval"
  | "unread"
  | "error"
  | "queued"
  | "offline";

export function StatusDot(props: { tone: StatusTone; label?: string }) {
  return (
    <span className={styles.wrap} title={props.label}>
      <span className={`${styles.dot} ${styles[props.tone]}`} aria-hidden="true" />
      {props.label ? <span className={styles.label}>{props.label}</span> : null}
    </span>
  );
}
