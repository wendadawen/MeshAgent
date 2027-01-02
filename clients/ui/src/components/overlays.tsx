// 浮层类积木：Portal 视口自适应弹层与菜单项、弹窗、提示条、大图预览（重导出）。

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  type ReactNode,
  type RefObject,
} from "react";
import { createPortal } from "react-dom";
import { isNarrowViewport } from "../lib/format";
import { Button } from "./controls";
import { Icon, type IconName } from "./Icon";
import { isNativeImeEvent } from "./keys";
import { Lightbox } from "./Lightbox";
import {
  POP_MARGIN,
  canRestoreFocus,
  clampToViewport,
  getFocusableElements,
  getViewportRect,
  isAtFocusStartEdge,
  registerEscapeHandler,
  suppressNextClick,
  useDismissOnObscured,
  useFocusTrap,
  useNarrowSheet,
  useViewportReposition,
} from "./overlayCore";
import {
  pushOverlayMask,
  useBackdropDismiss,
  useOverlayMaskCount,
  useRegisterOverlayMask,
} from "./overlayMask";
import layout from "./layout.module.css";
import styles from "./overlays.module.css";

export {
  Lightbox,
  clampToViewport,
  getViewportRect,
  pushOverlayMask,
  registerEscapeHandler,
  suppressNextClick,
  useBackdropDismiss,
  useDismissOnObscured,
  useFocusTrap,
  useOverlayMaskCount,
  useRegisterOverlayMask,
  useViewportReposition,
};

const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(" ");
const POP_GAP = 6;
const TOAST_GAP = 12;

function isTextEditable(el: Element | null): boolean {
  return (
    el instanceof HTMLElement &&
    (el.tagName === "TEXTAREA" || el.tagName === "INPUT" || el.isContentEditable)
  );
}

export { useNarrowSheet } from "./overlayCore";

/** WKWebView 中 compositionend 后同帧伴随 Escape 的拦截窗口（毫秒，与 keys.ts / overlayCore.ts 一致）。 */
const POST_COMP_ESCAPE_MS = 24;

function hasHiddenDisplayAncestor(el: HTMLElement): boolean {
  let cur: HTMLElement | null = el;
  while (cur) {
    if (window.getComputedStyle(cur).display === "none") return true;
    cur = cur.parentElement;
  }
  return false;
}

/** 同步可视视口（软键盘弹起后 visualViewport 收缩）到覆盖层 CSS 变量，避免底部抽屉/弹窗落入键盘区。 */
export function useOverlayVisualViewport(
  overlayRef: RefObject<HTMLElement | null>,
  active: boolean,
) {
  useEffect(() => {
    if (!active || typeof window === "undefined") return;
    const vv = window.visualViewport;
    const sync = () => {
      const el = overlayRef.current;
      if (!el) return;
      const top = vv?.offsetTop ?? 0;
      const height = vv?.height ?? window.innerHeight;
      el.style.setProperty("--ovl-top", `${Math.round(top)}px`);
      el.style.setProperty("--ovl-h", `${Math.round(height)}px`);
    };
    sync();
    vv?.addEventListener("resize", sync);
    vv?.addEventListener("scroll", sync);
    window.addEventListener("resize", sync);
    return () => {
      vv?.removeEventListener("resize", sync);
      vv?.removeEventListener("scroll", sync);
      window.removeEventListener("resize", sync);
    };
  }, [overlayRef, active]);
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
  const sheetOvlRef = useRef<HTMLDivElement>(null);
  const { placement, mobileSheet = false, sheetTitle, onDismiss, contentRef } = props;
  const sheetBackdrop = useBackdropDismiss(onDismiss, { stopPropagation: true });
  const dismissRef = useRef(onDismiss);
  dismissRef.current = onDismiss;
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
    blurredInputRef.current = isTextEditable(
      typeof document !== "undefined" ? document.activeElement : null,
    );
  } else if (!asSheet && wasSheetRef.current) {
    blurredInputRef.current = false;
  }
  wasSheetRef.current = asSheet;

  // 在进入桌面端弹层当次渲染同步捕获触发焦点，避免 React StrictMode 双挂载把 prevFocus 覆写为 pop 自身。
  const capturedDesktopPrevFocusRef = useRef<Element | null>(null);
  const wasDesktopRef = useRef(false);
  if (!asSheet && !wasDesktopRef.current) {
    const active = typeof document !== "undefined" ? document.activeElement : null;
    capturedDesktopPrevFocusRef.current =
      active && (!popRef.current || !popRef.current.contains(active)) ? active : null;
  } else if (asSheet && wasDesktopRef.current) {
    capturedDesktopPrevFocusRef.current = null;
  }
  wasDesktopRef.current = !asSheet;

  useEffect(() => {
    if (!asSheet) return;
    const active = document.activeElement;
    if (isTextEditable(active)) {
      blurredInputRef.current = true;
      (active as HTMLElement).blur();
    }
  }, [asSheet]);

  useOverlayVisualViewport(sheetOvlRef, asSheet);
  useFocusTrap(popRef, asSheet, () => !blurredInputRef.current);
  useRegisterOverlayMask(true);

  // 桌面端 Portal 脱离触发按钮 Tab 序：移焦至弹层、约束 Tab/Shift+Tab 不逃逸背景，按 Escape 安全归还焦点。
  useEffect(() => {
    if (asSheet) return;
    const pop = popRef.current;
    if (!pop) return;
    const prevFocus =
      capturedDesktopPrevFocusRef.current && !pop.contains(capturedDesktopPrevFocusRef.current)
        ? capturedDesktopPrevFocusRef.current
        : pop.contains(document.activeElement)
          ? null
          : document.activeElement;
    let restoreOnEscape = false;
    let lastCompositionEndAt: number | null = null;
    if (!pop.contains(document.activeElement)) {
      pop.focus({ preventScroll: true });
    }
    const onCompositionStart = () => {
      lastCompositionEndAt = null;
    };
    const onCompositionEnd = (e: CompositionEvent) => {
      lastCompositionEndAt = e.timeStamp;
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (isNativeImeEvent(e)) {
        lastCompositionEndAt = null;
        return;
      }
      if (e.key === "Escape") {
        // 输入法刚结束 24ms 内伴随的 Escape 不闩锁 restoreOnEscape，防误关后抢焦。
        if (lastCompositionEndAt !== null) {
          const delta = e.timeStamp - lastCompositionEndAt;
          lastCompositionEndAt = null;
          if (delta >= 0 && delta <= POST_COMP_ESCAPE_MS) return;
        }
        const cur = document.activeElement;
        if (cur === prevFocus || pop.contains(cur)) restoreOnEscape = true;
        return;
      }
      lastCompositionEndAt = null;
      // 若此前 Escape 被内部控件消费未关弹层，后续非 Escape 按键解除 restoreOnEscape，防日后误拉回 prevFocus。
      restoreOnEscape = false;
      // 含 [data-ss-pop] 的下拉选择器在弹层层面自管 Tab/Shift+Tab（含空态或粗指针焦点在 popRef 时）；
      // 其余桌面 Popover 一律在弹层内自闭环，避免焦点逃逸背景。
      if (
        e.key === "Tab" &&
        !e.defaultPrevented &&
        pop.contains(document.activeElement) &&
        !pop.querySelector("[data-ss-pop]")
      ) {
        const nodes = getFocusableElements(pop);
        if (nodes.length === 0) {
          e.preventDefault();
          pop.focus({ preventScroll: true });
          return;
        }
        const first = nodes[0]!;
        const last = nodes[nodes.length - 1]!;
        const cur = document.activeElement;
        if (e.shiftKey && isAtFocusStartEdge(pop, cur, first, nodes)) {
          e.preventDefault();
          last.focus({ preventScroll: true });
        } else if (!e.shiftKey && cur === last) {
          e.preventDefault();
          first.focus({ preventScroll: true });
        }
      }
    };
    const onPointerDown = (e: PointerEvent) => {
      if (e.target instanceof Node && !pop.contains(e.target)) {
        restoreOnEscape = false;
      }
    };
    window.addEventListener("compositionstart", onCompositionStart, true);
    window.addEventListener("compositionend", onCompositionEnd, true);
    window.addEventListener("keydown", onKeyDown, true);
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => {
      window.removeEventListener("compositionstart", onCompositionStart, true);
      window.removeEventListener("compositionend", onCompositionEnd, true);
      window.removeEventListener("keydown", onKeyDown, true);
      document.removeEventListener("pointerdown", onPointerDown, true);
      if (pop.isConnected) return;
      const cur = document.activeElement;
      if (
        restoreOnEscape &&
        canRestoreFocus(prevFocus) &&
        (cur === document.body || cur === null || pop.contains(cur))
      ) {
        prevFocus.focus({ preventScroll: true });
      }
    };
  }, [asSheet]);

  const place = useCallback(() => {
    if (asSheet) return;
    const anchor = anchorRef.current?.parentElement;
    const pop = popRef.current;
    if (!anchor || !pop) return;
    const rect = anchor.getBoundingClientRect();
    const { vx, vy, vw, vh } = getViewportRect();
    // 锚点或其祖先被隐藏（display:none）或完全滚出视口时直接收起，避免悬空贴边在 (8px, 8px)。
    const hasBox = rect.width > 0 || rect.height > 0;
    if (
      dismissRef.current &&
      ((hasBox &&
        (rect.bottom < vy || rect.top > vy + vh || rect.right < vx || rect.left > vx + vw)) ||
        (!hasBox && hasHiddenDisplayAncestor(anchor)))
    ) {
      dismissRef.current();
      return;
    }
    const maxW = Math.max(0, vw - POP_MARGIN * 2);
    const rawW = pop.offsetWidth || pop.getBoundingClientRect().width;
    const rawH = pop.offsetHeight || pop.getBoundingClientRect().height;
    const w = Math.min(rawW, maxW);
    const rawLeft = placement === "below-end" ? rect.right - w : rect.left;
    const left = clampToViewport(rawLeft, w, vx, vw);

    const spaceBelow = vy + vh - rect.bottom - POP_GAP - POP_MARGIN;
    const spaceAbove = rect.top - vy - POP_GAP - POP_MARGIN;
    const openAbove =
      placement === "above-start"
        ? !(rawH > spaceAbove && spaceBelow > spaceAbove)
        : rawH > spaceBelow && spaceAbove > spaceBelow;
    const availH = Math.max(0, vh - POP_MARGIN * 2);
    const sideSpace = Math.max(0, openAbove ? spaceAbove : spaceBelow);
    const maxH = Math.min(
      availH,
      sideSpace > 0 ? Math.max(Math.min(120, availH), sideSpace) : availH,
    );
    const h = Math.min(rawH, maxH);
    const rawTop = openAbove ? rect.top - POP_GAP - h : rect.bottom + POP_GAP;
    const top = clampToViewport(rawTop, h, vy, vh);

    pop.style.setProperty("--pop-x", `${Math.round(left)}px`);
    pop.style.setProperty("--pop-y", `${Math.round(top)}px`);
    pop.style.setProperty("--pop-max-w", `${Math.round(maxW)}px`);
    pop.style.setProperty("--pop-max-h", `${Math.round(maxH)}px`);
  }, [asSheet, placement]);

  useViewportReposition(popRef, place, anchorRef);

  if (asSheet) {
    return (
      <>
        <span ref={anchorRef} className={styles.popAnchor} aria-hidden="true" />
        {createPortal(
          <div ref={sheetOvlRef} data-mesh-popover="" className={styles.popOvl} {...sheetBackdrop}>
            <div
              ref={setPopRef}
              tabIndex={-1}
              role="dialog"
              aria-modal="true"
              aria-label={sheetTitle || "面板"}
              className={cx(styles.popSheet, props.className)}
            >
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
        <div
          ref={setPopRef}
          tabIndex={-1}
          data-mesh-popover=""
          className={cx(styles.pop, props.className)}
        >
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
  closeDisabled?: boolean;
  footer?: ReactNode;
  narrow?: boolean;
  children?: ReactNode;
}) {
  const { onClose, closeDisabled = false } = props;
  const ovlRef = useRef<HTMLDivElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  const backdrop = useBackdropDismiss(onClose, { enabled: !closeDisabled });
  const close = useRef(onClose);
  close.current = onClose;
  useOverlayVisualViewport(ovlRef, true);
  useFocusTrap(dialogRef, true);
  useRegisterOverlayMask(true);
  useEffect(() => {
    const offEscape = registerEscapeHandler(() => {
      if (closeDisabled) return true;
      close.current();
      return true;
    }, 1);
    return () => {
      offEscape();
    };
  }, [closeDisabled]);
  return createPortal(
    <div ref={ovlRef} className={styles.ovl} {...backdrop}>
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
          <button
            type="button"
            className={styles.dlgClose}
            aria-label="关闭"
            disabled={closeDisabled}
            onClick={onClose}
          >
            <Icon name="x" size={16} />
          </button>
        </div>
        {props.children ? <div className={styles.dlgBody}>{props.children}</div> : null}
        {props.footer ? <div className={styles.dlgFoot}>{props.footer}</div> : null}
      </div>
    </div>,
    document.body,
  );
}

/** 把提示放到当前操作区（最上层弹窗，否则输入区）上方居中，避免盖住按钮；都没有时靠底部。 */
function placeToasts(el: HTMLElement) {
  const anchor = [
    ...document.querySelectorAll<HTMLElement>('[role="dialog"], [data-toast-anchor]'),
  ].findLast((node) => !node.closest("[inert]"));
  const rect = anchor?.getBoundingClientRect();
  if (!rect) {
    el.style.removeProperty("--toast-x");
    el.style.removeProperty("--toast-b");
    return;
  }
  const height = window.innerHeight;
  const bottom = Math.min(height - rect.top + TOAST_GAP, height - el.offsetHeight - TOAST_GAP);
  el.style.setProperty("--toast-b", `${Math.round(bottom)}px`);
  // 窄屏翻页动画期间锚点仍在横移，直接取屏幕中线。
  const center = isNarrowViewport() ? window.innerWidth / 2 : rect.left + rect.width / 2;
  el.style.setProperty("--toast-x", `${Math.round(center)}px`);
}

/** 全局轻提示：内容由调用方控制，平时只有一条，下载进度可同时保留。 */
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
  const ref = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    if (ref.current) placeToasts(ref.current);
  }, [props.items]);
  if (props.items.length === 0) return null;
  return (
    <div ref={ref} className={styles.toasts}>
      {props.items.map((t) => {
        const isError = t.tone === "error";
        const interactive = Boolean(t.action) || isError;
        const sub = t.detail.trim();
        const showSub = Boolean(sub) && sub !== t.text.trim();
        const iconCls = isError
          ? styles.toastIcoErr
          : t.icon === "check"
            ? styles.toastIcoOk
            : t.icon === "alert"
              ? styles.toastIcoWarn
              : styles.toastIcoMuted;
        const { action } = t;
        return (
          <div
            key={t.id}
            role={isError ? "alert" : "status"}
            className={cx(styles.toast, interactive && styles.toastInteractive)}
          >
            <Icon name={t.icon} size={14} className={cx(styles.toastIco, iconCls)} />
            <div className={styles.toastBody}>
              <span className={styles.toastText}>{t.text}</span>
              {showSub ? <span className={styles.toastSub}>{sub}</span> : null}
            </div>
            {action ? (
              <Button
                size="xs"
                variant="link"
                onClick={() => {
                  props.onClose(t.id);
                  action.onClick();
                }}
              >
                {action.label}
              </Button>
            ) : null}
            {interactive ? (
              <button
                type="button"
                className={styles.toastClose}
                aria-label="关闭"
                onClick={() => props.onClose(t.id)}
              >
                <Icon name="x" size={12} />
              </button>
            ) : null}
          </div>
        );
      })}
    </div>
  );
}
