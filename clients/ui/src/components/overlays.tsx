// 浮层类积木：Portal 视口自适应弹层与菜单项、弹窗、提示条、大图预览。

import { useEffect, useLayoutEffect, useRef, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { Icon, type IconName } from "./Icon";
import { Button } from "./controls";
import { isNativeImeEvent } from "./keys";
import styles from "./overlays.module.css";

const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(" ");

const POP_MARGIN = 8;
const POP_GAP = 6;

/** 通过 Portal 挂到 body 顶层并按锚点与视口边界自动钳位，彻底避免被任意父容器 overflow 裁切或溢出窄屏。 */
export function Popover(props: {
  placement: "below-start" | "below-end" | "above-start";
  className?: string;
  children: ReactNode;
}) {
  const anchorRef = useRef<HTMLSpanElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const { placement } = props;

  useLayoutEffect(() => {
    const place = () => {
      const anchor = anchorRef.current?.parentElement;
      const pop = popRef.current;
      if (!anchor || !pop) return;
      const rect = anchor.getBoundingClientRect();
      const vw = window.innerWidth;
      const vh = window.innerHeight;
      // 使用 offsetWidth/offsetHeight 避免 pop-in 缩放动画首帧导致尺寸低估而越界。
      const rawW = pop.offsetWidth || pop.getBoundingClientRect().width;
      const rawH = pop.offsetHeight || pop.getBoundingClientRect().height;
      const w = Math.min(rawW, vw - POP_MARGIN * 2);
      const rawLeft = placement === "below-end" ? rect.right - w : rect.left;
      const left = Math.max(POP_MARGIN, Math.min(rawLeft, vw - w - POP_MARGIN));

      const spaceBelow = vh - rect.bottom - POP_GAP - POP_MARGIN;
      const spaceAbove = rect.top - POP_GAP - POP_MARGIN;
      const openAbove =
        placement === "above-start" || (rawH > spaceBelow && spaceAbove > spaceBelow);
      const maxH = Math.max(120, openAbove ? spaceAbove : spaceBelow);
      const h = Math.min(rawH, maxH);
      const top = openAbove
        ? Math.max(POP_MARGIN, rect.top - POP_GAP - h)
        : Math.min(vh - h - POP_MARGIN, rect.bottom + POP_GAP);

      pop.style.setProperty("--pop-x", `${Math.round(left)}px`);
      pop.style.setProperty("--pop-y", `${Math.round(top)}px`);
      pop.style.setProperty("--pop-max-h", `${Math.round(maxH)}px`);
    };

    place();
    const pop = popRef.current;
    const ro = typeof ResizeObserver !== "undefined" ? new ResizeObserver(place) : null;
    if (pop && ro) ro.observe(pop);
    let rafId = 0;
    const schedulePlace = (ev?: Event) => {
      if (ev && popRef.current && ev.target instanceof Node && popRef.current.contains(ev.target)) {
        return;
      }
      if (rafId) return;
      rafId = window.requestAnimationFrame(() => {
        rafId = 0;
        place();
      });
    };
    window.addEventListener("resize", schedulePlace);
    window.addEventListener("scroll", schedulePlace, { capture: true, passive: true });
    return () => {
      if (rafId) window.cancelAnimationFrame(rafId);
      ro?.disconnect();
      window.removeEventListener("resize", schedulePlace);
      window.removeEventListener("scroll", schedulePlace, true);
    };
  }, [placement, props.children]);

  return (
    <>
      <span ref={anchorRef} className={styles.popAnchor} aria-hidden="true" />
      {createPortal(
        <div ref={popRef} data-mesh-popover="" className={cx(styles.pop, props.className)}>
          {props.children}
        </div>,
        document.body,
      )}
    </>
  );
}

export function MenuTitle(props: { children: ReactNode }) {
  return <div className={styles.mh}>{props.children}</div>;
}

export function MenuSep() {
  return <div className={styles.sep} />;
}

export function MenuItem(props: {
  icon?: IconName;
  label: ReactNode;
  meta?: ReactNode;
  checked?: boolean;
  disabled?: boolean;
  onClick?: () => void;
}) {
  return (
    <button
      type="button"
      className={styles.mi}
      disabled={props.disabled}
      aria-checked={props.checked}
      onClick={props.onClick}
    >
      {props.icon ? <Icon name={props.icon} size={15} className={styles.miIco} /> : null}
      <span className={styles.miLabel}>{props.label}</span>
      {props.meta !== undefined ? <span className={styles.miMeta}>{props.meta}</span> : null}
      {props.checked !== undefined ? (
        <span className={styles.miCheck}>
          {props.checked ? <Icon name="check" size={14} /> : null}
        </span>
      ) : null}
    </button>
  );
}

export function Dialog(props: {
  title: string;
  onClose: () => void;
  footer?: ReactNode;
  narrow?: boolean;
  children: ReactNode;
}) {
  const { onClose } = props;
  const backdropDownRef = useRef(false);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented || isNativeImeEvent(e)) return;
      e.preventDefault();
      e.stopPropagation();
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);
  return (
    <div
      className={styles.ovl}
      onPointerDown={(e) => {
        backdropDownRef.current = e.target === e.currentTarget;
      }}
      onPointerCancel={() => {
        backdropDownRef.current = false;
      }}
      onClick={(e) => {
        const fromBackdrop = backdropDownRef.current;
        backdropDownRef.current = false;
        if (fromBackdrop && e.target === e.currentTarget) onClose();
      }}
    >
      <div
        className={cx(styles.dlg, props.narrow && styles.dlgNarrow)}
        role="dialog"
        aria-modal="true"
        aria-label={props.title}
      >
        <div className={styles.dlgHead}>
          <div className={styles.dlgTitle}>{props.title}</div>
          <button type="button" className={styles.dlgClose} aria-label="关闭" onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>
        <div className={styles.dlgBody}>{props.children}</div>
        {props.footer ? <div className={styles.dlgFoot}>{props.footer}</div> : null}
      </div>
    </div>
  );
}

/** 全局轻提示与独立错误提示条：错误具备明显错误语义边框与关闭按钮，带 `detail` 可展开查看。 */
export function Toasts(props: {
  items: {
    id: number;
    text: string;
    icon: IconName;
    tone: "info" | "error";
    detail: string;
    action?: { label: string; onClick: () => void };
  }[];
  onClose: (id: number) => void;
}) {
  if (props.items.length === 0) return null;
  return (
    <div className={styles.toasts}>
      {props.items.map((t) => {
        const isError = t.tone === "error";
        const interactive = Boolean(t.detail || t.action) || isError;
        return (
          <div
            key={t.id}
            role={isError ? "alert" : "status"}
            className={cx(
              styles.toast,
              isError && styles.toastError,
              interactive && styles.toastSticky,
            )}
          >
            <Icon name={t.icon} size={14} className={styles.toastIco} />
            <div className={styles.toastBody}>
              {t.text}
              {t.detail ? (
                <details className={styles.toastDetail}>
                  <summary>详情</summary>
                  <pre>{t.detail}</pre>
                </details>
              ) : null}
            </div>
            {t.action ? (
              <Button size="xs" onClick={t.action.onClick}>
                {t.action.label}
              </Button>
            ) : interactive ? (
              <button
                type="button"
                className={styles.toastClose}
                aria-label="关闭"
                onClick={() => props.onClose(t.id)}
              >
                <Icon name="x" size={13} />
              </button>
            ) : null}
          </div>
        );
      })}
    </div>
  );
}

export function Lightbox(props: { src: string; onClose: () => void; onDownload?: () => void }) {
  const { onClose, onDownload } = props;
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented || isNativeImeEvent(e)) return;
      e.preventDefault();
      e.stopPropagation();
      onClose();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onClose]);
  return (
    <div
      className={styles.lightbox}
      role="dialog"
      aria-modal="true"
      aria-label="图片预览"
      onClick={(e) => e.target === e.currentTarget && onClose()}
    >
      <img src={props.src} alt="" />
      <div className={styles.lbActs}>
        {onDownload ? (
          <button
            type="button"
            className={styles.lbBtn}
            aria-label="保存图片"
            title="保存到下载"
            onClick={onDownload}
          >
            <Icon name="download" size={18} />
          </button>
        ) : null}
        <button type="button" className={styles.lbBtn} aria-label="关闭" onClick={onClose}>
          <Icon name="x" size={18} />
        </button>
      </div>
    </div>
  );
}
