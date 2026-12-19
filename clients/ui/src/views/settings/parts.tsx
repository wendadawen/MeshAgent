// 设置页通用排版：分组标题、卡片、行、空状态行。

import { useState, type ReactNode } from "react";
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

export function Row(props: {
  label: ReactNode;
  sub?: ReactNode;
  hint?: string;
  mono?: boolean;
  stacked?: boolean;
  icon?: ReactNode;
  onClick?: () => void;
  children?: ReactNode;
}) {
  const [hintOpen, setHintOpen] = useState(false);
  const body = (
    <>
      {props.icon}
      <div className={styles.rowText}>
        <b>
          {props.label}
          {props.hint && !props.onClick ? (
            <button
              type="button"
              className={hintOpen ? `${styles.hint} ${styles.hintOn}` : styles.hint}
              aria-label="查看说明"
              aria-expanded={hintOpen}
              onClick={() => setHintOpen((v) => !v)}
            >
              <Icon name="info" size={13} />
            </button>
          ) : null}
        </b>
        {props.sub ? (
          <small className={props.mono ? styles.mono : undefined}>{props.sub}</small>
        ) : null}
        {props.hint && hintOpen ? <p className={styles.hintNote}>{props.hint}</p> : null}
      </div>
      {props.children}
    </>
  );
  const rowCls = props.stacked ? `${styles.row} ${styles.rowStacked}` : styles.row;
  return props.onClick ? (
    <button type="button" className={`${rowCls} ${styles.click}`} onClick={props.onClick}>
      {body}
    </button>
  ) : (
    <div className={rowCls}>{body}</div>
  );
}

export function Value(props: { children: ReactNode; tone?: "ok" | "off" }) {
  const tone = props.tone === "ok" ? styles.ok : props.tone === "off" ? styles.off : "";
  return <span className={`${styles.value} ${tone}`}>{props.children}</span>;
}

export function EmptyRow(props: { children: ReactNode }) {
  return <div className={styles.empty}>{props.children}</div>;
}

export function ModelCheckRow(props: {
  label: string;
  checked: boolean;
  disabled?: boolean;
  extra?: ReactNode;
  trailing?: ReactNode;
  onToggle: () => void;
}) {
  const button = (
    <button
      type="button"
      role="checkbox"
      aria-checked={props.checked}
      disabled={props.disabled}
      className={props.checked ? styles.checkRow : `${styles.checkRow} ${styles.checkRowOff}`}
      onClick={props.onToggle}
    >
      <span className={props.checked ? `${styles.checkBox} ${styles.checkBoxOn}` : styles.checkBox}>
        {props.checked ? <Icon name="check" size={12} /> : null}
      </span>
      <span className={styles.checkName}>{props.label}</span>
      {props.extra}
    </button>
  );
  if (!props.trailing) return button;
  return (
    <div className={styles.checkRowWrap}>
      {button}
      {props.trailing}
    </div>
  );
}
