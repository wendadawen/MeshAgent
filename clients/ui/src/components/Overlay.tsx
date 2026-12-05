// 统一弹层：点击遮罩或按 Esc 关闭。

import { useEffect, type ReactNode } from "react";
import styles from "./Overlay.module.css";

export function Overlay(props: { title: string; onClose: () => void; children: ReactNode }) {
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") props.onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [props]);

  return (
    <div className={styles.mask} onClick={props.onClose} role="presentation">
      <div
        className={styles.panel}
        role="dialog"
        aria-modal="true"
        aria-label={props.title}
        onClick={(event) => event.stopPropagation()}
      >
        <header className={styles.head}>
          <h2 className={styles.title}>{props.title}</h2>
          <button type="button" className={styles.close} onClick={props.onClose}>
            关闭
          </button>
        </header>
        {props.children}
      </div>
    </div>
  );
}
