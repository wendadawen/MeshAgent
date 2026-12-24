// 浮层类积木：Portal 视口自适应弹层与菜单项、弹窗、提示条、大图预览。

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ReactNode,
  type RefObject,
} from "react";
import { createPortal } from "react-dom";
import { observeElementResize } from "./asyncHooks";
import { Icon, type IconName } from "./Icon";
import { Button } from "./controls";
import { isNativeImeEvent } from "./keys";
import layout from "./layout.module.css";
import styles from "./overlays.module.css";

const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(" ");

const POP_MARGIN = 8;
const POP_GAP = 6;

type EscapeHandler = (e: KeyboardEvent) => boolean;

const escapeStack: Array<{ id: number; priority: number; handler: EscapeHandler }> = [];
let escapeSeq = 0;
let escapeListening = false;

function onGlobalEscape(e: KeyboardEvent) {
  if (e.key !== "Escape" || e.defaultPrevented || isNativeImeEvent(e)) return;
  const ordered = [...escapeStack].sort((a, b) => b.priority - a.priority || b.id - a.id);
  for (const item of ordered) {
    if (item.handler(e)) {
      e.preventDefault();
      e.stopPropagation();
      e.stopImmediatePropagation();
      return;
    }
  }
}

/** 按优先级 + LIFO 顺序分发 Escape：Popover（高优先级）始终先于 Dialog 关闭，即使同帧挂载也不反转。 */
export function registerEscapeHandler(handler: EscapeHandler, priority = 2): () => void {
  const id = (escapeSeq += 1);
  escapeStack.push({ id, priority, handler });
  if (!escapeListening) {
    window.addEventListener("keydown", onGlobalEscape);
    escapeListening = true;
  }
  return () => {
    const idx = escapeStack.findIndex((item) => item.id === id);
    if (idx >= 0) escapeStack.splice(idx, 1);
    if (escapeStack.length === 0 && escapeListening) {
      window.removeEventListener("keydown", onGlobalEscape);
      escapeListening = false;
    }
  };
}

/** 只消耗当前触摸/笔抬起后的合成点击；拖动取消、下一次按下和键盘激活不能被误吞。 */
export function suppressNextClick(down: PointerEvent) {
  if (down.pointerType !== "touch" && down.pointerType !== "pen") return;
  const ac = new AbortController();
  const options = { capture: true, signal: ac.signal };
  let timer = 0;
  const cleanup = () => {
    window.clearTimeout(timer);
    ac.abort();
  };
  document.addEventListener("pointerdown", cleanup, options);
  document.addEventListener("pointercancel", cleanup, options);
  window.addEventListener("blur", cleanup, options);
  document.addEventListener(
    "pointerup",
    (up) => {
      if (up.pointerId !== down.pointerId) return;
      document.addEventListener(
        "click",
        (click) => {
          // Android WebView 触摸合成的 click 可能携带 pointerId=-1，仅当为其他有效指针时放行。
          if (
            !click.detail ||
            ("pointerId" in click &&
              typeof click.pointerId === "number" &&
              click.pointerId >= 0 &&
              click.pointerId !== down.pointerId)
          ) {
            return;
          }
          cleanup();
          click.preventDefault();
          click.stopImmediatePropagation();
        },
        options,
      );
      timer = window.setTimeout(cleanup, 400);
    },
    options,
  );
}

interface ViewportRect {
  vx: number;
  vy: number;
  vw: number;
  vh: number;
}

export function getViewportRect(): ViewportRect {
  const vv = window.visualViewport;
  return {
    vx: vv?.offsetLeft ?? 0,
    vy: vv?.offsetTop ?? 0,
    vw: vv?.width ?? window.innerWidth,
    vh: vv?.height ?? window.innerHeight,
  };
}

export function clampToViewport(
  value: number,
  size: number,
  origin: number,
  extent: number,
  margin = POP_MARGIN,
): number {
  return Math.max(origin + margin, Math.min(value, origin + extent - size - margin));
}

/** 监听尺寸变化、窗口滚动与可视视口变化并在 rAF 内合并重定位浮层。 */
export function useViewportReposition(targetRef: RefObject<HTMLElement | null>, place: () => void) {
  useLayoutEffect(() => {
    place();
    const offResize = observeElementResize(targetRef.current, place);
    let rafId = 0;
    const schedulePlace = (ev?: Event) => {
      if (
        ev &&
        targetRef.current &&
        ev.target instanceof Node &&
        targetRef.current.contains(ev.target)
      ) {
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
    const vv = window.visualViewport;
    vv?.addEventListener("resize", schedulePlace);
    vv?.addEventListener("scroll", schedulePlace);
    return () => {
      if (rafId) window.cancelAnimationFrame(rafId);
      offResize();
      window.removeEventListener("resize", schedulePlace);
      window.removeEventListener("scroll", schedulePlace, true);
      vv?.removeEventListener("resize", schedulePlace);
      vv?.removeEventListener("scroll", schedulePlace);
    };
  }, [targetRef, place]);
}

export const NARROW_SHEET_QUERY = "(max-width: 959px)";

function useNarrowSheet(enabled: boolean): boolean {
  const [narrow, setNarrow] = useState(
    () => enabled && typeof window !== "undefined" && window.matchMedia(NARROW_SHEET_QUERY).matches,
  );
  useEffect(() => {
    if (!enabled || typeof window === "undefined") {
      setNarrow(false);
      return;
    }
    const media = window.matchMedia(NARROW_SHEET_QUERY);
    setNarrow(media.matches);
    const onChange = () => setNarrow(media.matches);
    media.addEventListener("change", onChange);
    return () => media.removeEventListener("change", onChange);
  }, [enabled]);
  return narrow;
}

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

  useEffect(() => {
    if (!asSheet) return;
    // 打开底部抽屉前主动收起输入焦点，避免软键盘回落造成视口跳动与二次弹出感。
    const active = document.activeElement;
    if (
      active instanceof HTMLElement &&
      (active.tagName === "TEXTAREA" || active.tagName === "INPUT")
    ) {
      active.blur();
    }
  }, [asSheet]);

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
    const maxH = Math.max(120, openAbove ? spaceAbove : spaceBelow);
    const h = Math.min(rawH, maxH);
    const top = openAbove
      ? Math.max(vy + POP_MARGIN, rect.top - POP_GAP - h)
      : Math.min(vy + vh - h - POP_MARGIN, rect.bottom + POP_GAP);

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
            <div ref={setPopRef} className={cx(styles.popSheet, props.className)}>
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

const FOCUSABLE_SELECTOR =
  'button:not(:disabled), [href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex="-1"])';

const focusTrapStack: HTMLElement[] = [];

function restoreFocus(el: Element | null) {
  if (el instanceof HTMLElement && el.isConnected) {
    el.focus({ preventScroll: true });
  }
}

/** 共享焦点陷阱：激活时自动移入焦点、拦截 Tab 在容器内循环并在退出时按需归还焦点；多层叠放仅顶层生效。 */
export function useFocusTrap(
  containerRef: RefObject<HTMLElement | null>,
  active = true,
  shouldRestoreFocus?: () => boolean,
) {
  const shouldRestoreRef = useRef(shouldRestoreFocus);
  shouldRestoreRef.current = shouldRestoreFocus;
  useEffect(() => {
    if (!active) return;
    const container = containerRef.current;
    if (!container) return;
    const prevFocus = document.activeElement;
    focusTrapStack.push(container);
    if (!container.contains(prevFocus)) {
      container.focus({ preventScroll: true });
    }
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Tab" || e.defaultPrevented) return;
      if (focusTrapStack[focusTrapStack.length - 1] !== container) return;
      const nodes = Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR));
      if (nodes.length === 0) {
        e.preventDefault();
        container.focus({ preventScroll: true });
        return;
      }
      const first = nodes[0]!;
      const last = nodes[nodes.length - 1]!;
      const cur = document.activeElement;
      if (e.shiftKey) {
        if (cur === first || !container.contains(cur) || cur === container) {
          e.preventDefault();
          last.focus();
        }
      } else if (cur === last || !container.contains(cur)) {
        e.preventDefault();
        first.focus();
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("keydown", onKeyDown);
      const idx = focusTrapStack.lastIndexOf(container);
      if (idx >= 0) focusTrapStack.splice(idx, 1);
      if (shouldRestoreRef.current ? shouldRestoreRef.current() : true) {
        restoreFocus(prevFocus);
      }
    };
  }, [containerRef, active]);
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
