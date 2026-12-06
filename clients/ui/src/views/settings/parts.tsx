// 设置页通用排版：分组标题、卡片、行、空状态行。

import type { ReactNode } from "react";
import { Icon } from "../../components/Icon";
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

/** 说明文字默认收起：悬停或聚焦 ⓘ 时才显示。 */
function Hint(props: { text: string }) {
  return (
    <span className={styles.hint} tabIndex={0} aria-label={props.text}>
      <Icon name="info" size={13} />
      <span className={styles.tip} role="tooltip">
        {props.text}
      </span>
    </span>
  );
}

export function Row(props: {
  label: ReactNode;
  sub?: ReactNode;
  hint?: string;
  mono?: boolean;
  icon?: ReactNode;
  onClick?: () => void;
  children?: ReactNode;
}) {
  const body = (
    <>
      {props.icon}
      <div className={styles.rowText}>
        <b>
          {props.label}
          {props.hint ? <Hint text={props.hint} /> : null}
        </b>
        {props.sub ? (
          <small className={props.mono ? styles.mono : undefined}>{props.sub}</small>
        ) : null}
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
