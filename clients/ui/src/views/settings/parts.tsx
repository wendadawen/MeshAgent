// 设置页通用排版：分组标题、卡片、行、空状态行。

import type { ReactNode } from "react";
import styles from "./Settings.module.css";

export function Group(props: { title: string; extra?: ReactNode }) {
  return (
    <div className={styles.group}>
      {props.title}
      {props.extra ? (
        <>
          <span className={styles.spacer} />
          {props.extra}
        </>
      ) : null}
    </div>
  );
}

export function Card(props: { children: ReactNode }) {
  return <div className={styles.card}>{props.children}</div>;
}

export function Row(props: { label: ReactNode; sub?: ReactNode; mono?: boolean; icon?: ReactNode; onClick?: () => void; children?: ReactNode }) {
  const body = (
    <>
      {props.icon}
      <div className={styles.rowText}>
        <b>{props.label}</b>
        {props.sub ? <small className={props.mono ? styles.mono : undefined}>{props.sub}</small> : null}
      </div>
      {props.children}
    </>
  );
  return props.onClick ? (
    <button type="button" className={`${styles.row} ${styles.click}`} onClick={props.onClick}>
      {body}
    </button>
  ) : (
    <div className={styles.row}>{body}</div>
  );
}

export function Value(props: { children: ReactNode; tone?: "ok" | "off" }) {
  const tone = props.tone === "ok" ? styles.ok : props.tone === "off" ? styles.off : "";
  return <span className={`${styles.value} ${tone}`}>{props.children}</span>;
}

export function EmptyRow(props: { children: ReactNode }) {
  return <div className={styles.empty}>{props.children}</div>;
}
