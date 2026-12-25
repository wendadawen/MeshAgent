// 浮层类积木：Portal 视口自适应弹层与菜单项、弹窗、提示条、大图预览。

import { useCallback, useEffect, useRef, type ReactNode, type RefObject } from "react";
import { createPortal } from "react-dom";
import { Button } from "./controls";
import { Icon, type IconName } from "./Icon";
import {
  POP_MARGIN,
  clampToViewport,
  getViewportRect,
  registerEscapeHandler,
  suppressNextClick,
  useFocusTrap,
  useNarrowSheet,
  useViewportReposition,
} from "./overlayCore";
import layout from "./layout.module.css";
import styles from "./overlays.module.css";

export {
  clampToViewport,
  getViewportRect,
  registerEscapeHandler,
  suppressNextClick,
  useFocusTrap,
  useViewportReposition,
};

const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(" ");

const POP_GAP = 6;

/** 通过 Portal 挂到 body 顶层并按锚点与可视视口边界自动钳位；开启 `mobileSheet` 时窄屏升级为全宽底部抽屉。 */
export function Popover(props: {
  placement: "below-start" | "below-end" | "above-start";
  mobileSheet?: boolean;
  sheetTitle?: string;
  onDismiss?: () => void;
  contentRef?: RefObject<HTMLDivElement | null>;
  className?: string;
  children: ReactNode;
}) {
  const anchorRef = useRef<HTMLSpanElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const backdropDownRef = useRef(false);
  const { placement, mobileSheet = false, sheetTitle, onDismiss, contentRef } = props;
  const asSheet = useNarrowSheet(mobileSheet);
  const setPopRef = useCallback(
    (node: HTMLDivElement | null) => {
      popRef.current = node;
      if (contentRef) contentRef.current = node;
    },
    [contentRef],
  );

  // 抽屉打开前若焦点在输入控件上则主动失焦，关闭时不回焦该输入控件防移动端软键盘二次弹出。
  const blurredInputRef = useRef(false);
  const wasSheetRef = useRef(false);
  if (asSheet && !wasSheetRef.current) {
    const active = typeof document !== "undefined" ? document.activeElement : null;
    blurredInputRef.current =
      active instanceof HTMLElement &&
      (active.tagName === "TEXTAREA" || active.tagName === "INPUT" || active.isContentEditable);
  } else if (!asSheet && wasSheetRef.current) {
    blurredInputRef.current = false;
  }
  wasSheetRef.current = asSheet;

  useEffect(() => {
    if (!asSheet) return;
    // 打开底部抽屉前主动收起输入焦点，避免软键盘回落造成视口跳动与二次弹出感。
    const active = document.activeElement;
    if (
      active instanceof HTMLElement &&
      (active.tagName === "TEXTAREA" || active.tagName === "INPUT" || active.isContentEditable)
    ) {
      blurredInputRef.current = true;
      active.blur();
    }
  }, [asSheet]);

  useFocusTrap(popRef, asSheet, () => !blurredInputRef.current);

  const place = useCallback(() => {
    if (asSheet) return;
    const anchor = anchorRef.current?.parentElement;
    const pop = popRef.current;
    if (!anchor || !pop) return;
    const rect = anchor.getBoundingClientRect();
    const { vx, vy, vw, vh } = getViewportRect();
    // 使用 offsetWidth/offsetHeight 避免 pop-in 缩放动画首帧导致尺寸低估而越界。
    const rawW = pop.offsetWidth || pop.getBoundingClientRect().width;
    const rawH = pop.offsetHeight || pop.getBoundingClientRect().height;
    const w = Math.min(rawW, vw - POP_MARGIN * 2);
    const rawLeft = placement === "below-end" ? rect.right - w : rect.left;
    const left = clampToViewport(rawLeft, w, vx, vw);

    const spaceBelow = vy + vh - rect.bottom - POP_GAP - POP_MARGIN;
    const spaceAbove = rect.top - vy - POP_GAP - POP_MARGIN;
    const openAbove = placement === "above-start" || (rawH > spaceBelow && spaceAbove > spaceBelow);
    const availH = Math.max(120, vh - POP_MARGIN * 2);
    const maxH = Math.min(availH, Math.max(120, openAbove ? spaceAbove : spaceBelow));
    const h = Math.min(rawH, maxH);
    const rawTop = openAbove ? rect.top - POP_GAP - h : rect.bottom + POP_GAP;
    const top = clampToViewport(rawTop, h, vy, vh);

    pop.style.setProperty("--pop-x", `${Math.round(left)}px`);
    pop.style.setProperty("--pop-y", `${Math.round(top)}px`);
    pop.style.setProperty("--pop-max-h", `${Math.round(maxH)}px`);
  }, [asSheet, placement]);

  useViewportReposition(popRef, place);

  if (asSheet) {
    return (
      <>
        <span ref={anchorRef} className={styles.popAnchor} aria-hidden="true" />
        {createPortal(
          <div
            data-mesh-popover=""
            className={styles.popOvl}
            onPointerDown={(e) => {
              backdropDownRef.current = e.target === e.currentTarget;
              if (backdropDownRef.current) e.stopPropagation();
            }}
            onPointerCancel={() => {
              backdropDownRef.current = false;
            }}
            onClick={(e) => {
              const fromBackdrop = backdropDownRef.current;
              backdropDownRef.current = false;
              if (fromBackdrop && e.target === e.currentTarget) {
                e.stopPropagation();
                onDismiss?.();
              }
            }}
          >
            <div ref={setPopRef} tabIndex={-1} className={cx(styles.popSheet, props.className)}>
              <span className={styles.sheetHandle} aria-hidden="true" />
              {sheetTitle ? (
                <div className={styles.popSheetHead}>
                  <span className={styles.popSheetTitle}>{sheetTitle}</span>
                  {onDismiss ? (
                    <button
                      type="button"
                      className={styles.dlgClose}
                      aria-label="关闭"
                      onClick={onDismiss}
                    >
                      <Icon name="x" size={16} />
                    </button>
                  ) : null}
                </div>
              ) : null}
              <div className={styles.popSheetBody}>{props.children}</div>
            </div>
          </div>,
          document.body,
        )}
      </>
    );
  }

  return (
    <>
      <span ref={anchorRef} className={styles.popAnchor} aria-hidden="true" />
      {createPortal(
        <div ref={setPopRef} data-mesh-popover="" className={cx(styles.pop, props.className)}>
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
      role={props.checked !== undefined ? "menuitemcheckbox" : "menuitem"}
      className={styles.mi}
      disabled={props.disabled}
      aria-checked={props.checked}
      onClick={props.onClick}
    >
      {props.icon ? <Icon name={props.icon} size={15} className={styles.miIco} /> : null}
      <span className={styles.miLabel}>{props.label}</span>
      {props.meta !== undefined ? <span className={layout.menuMeta}>{props.meta}</span> : null}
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
  const dialogRef = useRef<HTMLDivElement>(null);
  const backdropDownRef = useRef(false);
  const close = useRef(onClose);
  close.current = onClose;
  useFocusTrap(dialogRef, true);
  useEffect(() => {
    const offEscape = registerEscapeHandler(() => {
      close.current();
      return true;
    }, 1);
    return () => {
      offEscape();
    };
  }, []);
  return createPortal(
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
        ref={dialogRef}
        tabIndex={-1}
        className={cx(styles.dlg, props.narrow && styles.dlgNarrow)}
        role="dialog"
        aria-modal="true"
        aria-label={props.title}
      >
        <span className={styles.sheetHandle} aria-hidden="true" />
        <div className={styles.dlgHead}>
          <div className={styles.dlgTitle}>{props.title}</div>
          <button type="button" className={styles.dlgClose} aria-label="关闭" onClick={onClose}>
            <Icon name="x" size={16} />
          </button>
        </div>
        <div className={styles.dlgBody}>{props.children}</div>
        {props.footer ? <div className={styles.dlgFoot}>{props.footer}</div> : null}
      </div>
    </div>,
    document.body,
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
            ) : null}
            {interactive ? (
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
  const boxRef = useRef<HTMLDivElement>(null);
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  useFocusTrap(boxRef, true);
  useEffect(() => {
    const offEscape = registerEscapeHandler(() => {
      closeRef.current();
      return true;
    }, 3);
    return () => {
      offEscape();
    };
  }, []);
  return createPortal(
    <div
      ref={boxRef}
      tabIndex={-1}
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
    </div>,
    document.body,
  );
}
