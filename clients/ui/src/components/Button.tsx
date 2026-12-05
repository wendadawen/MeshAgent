// 小巧圆润的按钮，只负责呈现按下与禁用。

import type { ReactNode } from "react";
import styles from "./Button.module.css";

type Variant = "primary" | "secondary" | "ghost" | "danger";

export function Button(props: {
  variant?: Variant;
  type?: "button" | "submit";
  disabled?: boolean;
  title?: string;
  onClick?: () => void;
  children: ReactNode;
}) {
  const variant = props.variant ?? "secondary";
  return (
    <button
      type={props.type ?? "button"}
      className={`${styles.btn} ${styles[variant]}`}
      disabled={props.disabled}
      title={props.title}
      onClick={props.onClick}
    >
      {props.children}
    </button>
  );
}
