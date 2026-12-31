// 浮层核心原语：Escape 优先级栈、触摸防穿透、视口钳位重定位、焦点陷阱与窄屏抽屉媒体查询。

import { useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { observeElementResize } from "./asyncHooks";
import { isNativeImeEvent } from "./keys";

export const POP_MARGIN = 8;

type EscapeHandler = (e: KeyboardEvent) => boolean;

const escapeStack: Array<{ id: number; priority: number; handler: EscapeHandler }> = [];
let escapeSeq = 0;
let escapeListening = false;

/** WKWebView 中 compositionend 后同帧伴随 Escape 的拦截窗口（毫秒，与 keys.ts 保持一致）。 */
const POST_COMP_ESCAPE_MS = 24;
let lastCompositionEndAt: number | null = null;

function onGlobalCompositionStart() {
  lastCompositionEndAt = null;
}

function onGlobalCompositionEnd(e: CompositionEvent) {
  lastCompositionEndAt = e.timeStamp;
}

function onGlobalEscape(e: KeyboardEvent) {
  if (e.key !== "Escape") {
    lastCompositionEndAt = null;
    return;
  }
  if (e.defaultPrevented || isNativeImeEvent(e)) {
    lastCompositionEndAt = null;
    return;
  }
  if (lastCompositionEndAt !== null) {
    const delta = e.timeStamp - lastCompositionEndAt;
    lastCompositionEndAt = null;
    if (delta >= 0 && delta <= POST_COMP_ESCAPE_MS) return;
  }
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
    window.addEventListener("compositionstart", onGlobalCompositionStart, true);
    window.addEventListener("compositionend", onGlobalCompositionEnd, true);
    escapeListening = true;
  }
  return () => {
    const idx = escapeStack.findIndex((item) => item.id === id);
    if (idx >= 0) escapeStack.splice(idx, 1);
    if (escapeStack.length === 0 && escapeListening) {
      window.removeEventListener("keydown", onGlobalEscape);
      window.removeEventListener("compositionstart", onGlobalCompositionStart, true);
      window.removeEventListener("compositionend", onGlobalCompositionEnd, true);
      lastCompositionEndAt = null;
      escapeListening = false;
    }
  };
}

/** 触摸按下后若 pointerup 落入沙箱 iframe 等丢事件场景，超时兜底清理全局捕获监听器。 */
const SUPPRESS_CLICK_FALLBACK_MS = 2000;

/** 仅消耗本次主指针（鼠标/触摸/手写笔）按下关闭浮层后的那一次点击；右键、拖动取消、新手势和键盘激活不被误吞。 */
export function suppressNextClick(down: PointerEvent) {
  if (typeof down.button === "number" && down.button > 0) return;
  const ac = new AbortController();
  const options = { capture: true, signal: ac.signal };
  let timer = 0;
  const cleanup = () => {
    window.clearTimeout(timer);
    ac.abort();
  };
  timer = window.setTimeout(cleanup, SUPPRESS_CLICK_FALLBACK_MS);
  document.addEventListener("pointerdown", cleanup, options);
  document.addEventListener("pointercancel", cleanup, options);
  window.addEventListener("blur", cleanup, options);
  document.addEventListener(
    "pointerup",
    (up) => {
      if (up.pointerId !== down.pointerId) return;
      window.clearTimeout(timer);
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

const LAYOUT_TRANSITION_PROPS = new Set([
  "all",
  "transform",
  "translate",
  "scale",
  "width",
  "height",
  "min-width",
  "max-width",
  "min-height",
  "max-height",
  "top",
  "right",
  "bottom",
  "left",
  "inset",
  "margin",
  "margin-top",
  "margin-right",
  "margin-bottom",
  "margin-left",
  "padding",
  "padding-top",
  "padding-right",
  "padding-bottom",
  "padding-left",
  "flex",
  "flex-basis",
  "flex-grow",
  "flex-shrink",
  "grid-template-columns",
  "grid-template-rows",
  "gap",
  "font-size",
]);

/** 监听尺寸变化、锚点位移动画、窗口滚动与可视视口变化并在 rAF 内合并重定位浮层。 */
export function useViewportReposition(
  targetRef: RefObject<HTMLElement | null>,
  place: () => void,
  anchorRef?: RefObject<HTMLElement | null>,
) {
  useLayoutEffect(() => {
    place();
    const offResize = observeElementResize(targetRef.current, place);
    const anchor = anchorRef?.current?.parentElement ?? anchorRef?.current ?? null;
    const offAnchorResize = anchor ? observeElementResize(anchor, place) : () => undefined;
    let rafId = 0;
    let transRafId = 0;
    let transDeadline = 0;
    const activeTransitions = new Map<EventTarget, Set<string>>();
    const isInsideTarget = (ev: Event) =>
      Boolean(
        targetRef.current && ev.target instanceof Node && targetRef.current.contains(ev.target),
      );
    const isRelevantTransition = (ev: TransitionEvent) =>
      !isInsideTarget(ev) && LAYOUT_TRANSITION_PROPS.has(ev.propertyName);
    const stopTransitionLoop = () => {
      transDeadline = 0;
      if (transRafId) {
        window.cancelAnimationFrame(transRafId);
        transRafId = 0;
      }
    };
    const schedulePlace = (ev?: Event) => {
      if (ev && isInsideTarget(ev)) return;
      if (rafId) return;
      rafId = window.requestAnimationFrame(() => {
        rafId = 0;
        place();
      });
    };
    const trackTransition = (ev: TransitionEvent) => {
      if (!isRelevantTransition(ev) || !ev.target) return;
      let props = activeTransitions.get(ev.target);
      if (!props) {
        props = new Set();
        activeTransitions.set(ev.target, props);
      }
      props.add(ev.propertyName);
      transDeadline = Math.max(transDeadline, performance.now() + 400);
      if (transRafId) return;
      const tick = () => {
        place();
        if (activeTransitions.size > 0 && performance.now() < transDeadline) {
          transRafId = window.requestAnimationFrame(tick);
        } else {
          activeTransitions.clear();
          stopTransitionLoop();
        }
      };
      transRafId = window.requestAnimationFrame(tick);
    };
    const onTransitionFinish = (ev: TransitionEvent) => {
      if (!isRelevantTransition(ev) || !ev.target) return;
      const props = activeTransitions.get(ev.target);
      if (props) {
        props.delete(ev.propertyName);
        if (props.size === 0) activeTransitions.delete(ev.target);
      }
      if (activeTransitions.size === 0) stopTransitionLoop();
      schedulePlace(ev);
    };
    window.addEventListener("resize", schedulePlace);
    window.addEventListener("scroll", schedulePlace, { capture: true, passive: true });
    window.addEventListener("transitionrun", trackTransition, { capture: true, passive: true });
    window.addEventListener("transitionend", onTransitionFinish, { capture: true, passive: true });
    window.addEventListener("transitioncancel", onTransitionFinish, {
      capture: true,
      passive: true,
    });
    const vv = window.visualViewport;
    vv?.addEventListener("resize", schedulePlace);
    vv?.addEventListener("scroll", schedulePlace);
    return () => {
      if (rafId) window.cancelAnimationFrame(rafId);
      activeTransitions.clear();
      stopTransitionLoop();
      offResize();
      offAnchorResize();
      window.removeEventListener("resize", schedulePlace);
      window.removeEventListener("scroll", schedulePlace, true);
      window.removeEventListener("transitionrun", trackTransition, true);
      window.removeEventListener("transitionend", onTransitionFinish, true);
      window.removeEventListener("transitioncancel", onTransitionFinish, true);
      vv?.removeEventListener("resize", schedulePlace);
      vv?.removeEventListener("scroll", schedulePlace);
    };
  }, [targetRef, place, anchorRef]);
}

const NARROW_SHEET_QUERY = "(max-width: 959px)";

export function useNarrowSheet(enabled: boolean): boolean {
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

/** 当锚点祖先被隐藏/置为 inert，或顶层新挂载外部模态 dialog 时自动收起非模态下拉 Portal，防悬空残留。 */
export function useDismissOnObscured(
  anchorRef: RefObject<HTMLElement | null>,
  contentRef: RefObject<HTMLElement | null>,
  open: boolean,
  onClose: () => void,
) {
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  useEffect(() => {
    if (!open || typeof MutationObserver === "undefined") return;
    const anchor = anchorRef.current;
    if (!anchor) return;
    const isObscuredByAncestor = () => Boolean(anchor.closest("[hidden], [inert]"));
    const isObscuredByNewDialog = (initialDialogs: Set<Element>) => {
      const popHost = contentRef.current?.closest("[data-mesh-popover]") ?? contentRef.current;
      const dialogs = document.querySelectorAll('[role="dialog"]');
      for (const dlg of dialogs) {
        if (initialDialogs.has(dlg)) continue;
        if (dlg.contains(anchor)) continue;
        if (popHost && (dlg === popHost || popHost.contains(dlg) || dlg.contains(popHost))) {
          continue;
        }
        return true;
      }
      return false;
    };
    if (isObscuredByAncestor()) {
      closeRef.current();
      return;
    }
    const hasAddedDialog = (nodes: NodeList) => {
      for (const node of nodes) {
        if (!(node instanceof Element)) continue;
        if (node.getAttribute("role") === "dialog") return true;
        if (node.firstElementChild && node.querySelector('[role="dialog"]')) return true;
      }
      return false;
    };
    const initialDialogs = new Set(document.querySelectorAll('[role="dialog"]'));
    const obs = new MutationObserver((records) => {
      let checkAncestor = false;
      let checkDialog = false;
      for (const rec of records) {
        if (rec.type === "attributes") {
          if (rec.attributeName === "hidden" || rec.attributeName === "inert") {
            checkAncestor = true;
          } else if (
            rec.attributeName === "role" &&
            rec.target instanceof Element &&
            rec.target.getAttribute("role") === "dialog"
          ) {
            checkDialog = true;
          }
        } else if (rec.type === "childList" && rec.addedNodes.length > 0) {
          if (hasAddedDialog(rec.addedNodes)) checkDialog = true;
        }
        if (checkAncestor && checkDialog) break;
      }
      if (
        (checkAncestor && isObscuredByAncestor()) ||
        (checkDialog && isObscuredByNewDialog(initialDialogs))
      ) {
        closeRef.current();
      }
    });
    let p: Element | null = anchor;
    while (p) {
      obs.observe(p, { attributes: true, attributeFilter: ["hidden", "inert"] });
      p = p.parentElement;
    }
    obs.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["role"],
    });
    return () => obs.disconnect();
  }, [anchorRef, contentRef, open]);
}

const FOCUSABLE_SELECTOR =
  'button:not(:disabled), [href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), details > summary:first-of-type, [tabindex]:not([tabindex="-1"])';

interface FocusTrapEntry {
  container: HTMLElement;
  prevFocus: Element | null;
}

const focusTrapStack: FocusTrapEntry[] = [];

function isElementVisible(el: HTMLElement, boundary?: HTMLElement): boolean {
  let cur: HTMLElement | null = el;
  while (cur) {
    const cs = window.getComputedStyle(cur);
    if (cs.display === "none" || cs.visibility === "hidden" || cs.visibility === "collapse") {
      return false;
    }
    if (cur === boundary) break;
    cur = cur.parentElement;
  }
  return true;
}

function isInsideClosedDetails(el: HTMLElement, boundary?: HTMLElement): boolean {
  let cur: HTMLElement | null = el;
  while (cur && cur !== boundary) {
    const parent: HTMLElement | null = cur.parentElement;
    if (parent instanceof HTMLDetailsElement && !parent.open) {
      const firstSummary = parent.querySelector(":scope > summary");
      if (!firstSummary || (cur !== firstSummary && !firstSummary.contains(cur))) {
        return true;
      }
    }
    cur = parent;
  }
  return false;
}

export function canRestoreFocus(el: Element | null): el is HTMLElement {
  if (!(el instanceof HTMLElement) || !el.isConnected) return false;
  if ("disabled" in el && Boolean((el as HTMLButtonElement).disabled)) return false;
  if (el.matches(":disabled") || el.closest("[hidden], [inert]")) return false;
  if (isInsideClosedDetails(el)) return false;
  return isElementVisible(el);
}

export function getFocusableElements(container: HTMLElement): HTMLElement[] {
  return Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter((el) =>
    isElementFocusable(el, container),
  );
}

/** 判断当前焦点是否处于容器起始边界（container 本身、first、或文档序排在 first 之前的非 Tab 子节点）。 */
export function isAtFocusStartEdge(
  container: HTMLElement,
  cur: Element | null,
  first: HTMLElement,
  nodes: readonly HTMLElement[],
): boolean {
  if (!cur || cur === first || cur === container || !container.contains(cur)) return true;
  return (
    !(cur instanceof HTMLElement && nodes.includes(cur)) &&
    Boolean(first.compareDocumentPosition(cur) & Node.DOCUMENT_POSITION_PRECEDING)
  );
}

function restoreFocus(el: Element | null) {
  if (el instanceof HTMLElement && el.isConnected) {
    el.focus({ preventScroll: true });
  }
}

/** 过滤 hidden / [inert] / 折叠 details / display:none / visibility:hidden 不可见节点，兼容无布局引擎的测试环境。 */
function isElementFocusable(el: HTMLElement, boundary: HTMLElement): boolean {
  if (el.tabIndex < 0) return false;
  if (el.closest("[hidden], [inert]")) return false;
  if (isInsideClosedDetails(el, boundary)) return false;
  return isElementVisible(el, boundary);
}

/** 共享焦点陷阱：自动移入焦点、过滤不可见节点循环 Tab，并在多层叠放时避免非栈顶卸载抢走顶层焦点。 */
export function useFocusTrap(
  containerRef: RefObject<HTMLElement | null>,
  active = true,
  shouldRestoreFocus?: () => boolean,
) {
  const shouldRestoreRef = useRef(shouldRestoreFocus);
  shouldRestoreRef.current = shouldRestoreFocus;
  const activeRef = useRef(active);
  activeRef.current = active;
  // 在 active 变真当次渲染同步捕获聚焦元素，防止 commit 期子级 autoFocus 抢焦后丢失归还目标。
  const wasActiveRef = useRef(false);
  const capturedPrevFocusRef = useRef<Element | null>(null);
  if (active && !wasActiveRef.current) {
    capturedPrevFocusRef.current = typeof document !== "undefined" ? document.activeElement : null;
  } else if (!active && wasActiveRef.current) {
    capturedPrevFocusRef.current = null;
  }
  wasActiveRef.current = active;
  useEffect(() => {
    if (!active) return;
    const container = containerRef.current;
    if (!container) return;
    const captured = capturedPrevFocusRef.current;
    const prevFocus = captured && !container.contains(captured) ? captured : document.activeElement;
    const entry: FocusTrapEntry = { container, prevFocus };
    focusTrapStack.push(entry);
    if (!container.contains(document.activeElement)) {
      container.focus({ preventScroll: true });
    }
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Tab" || e.defaultPrevented) return;
      if (focusTrapStack[focusTrapStack.length - 1]?.container !== container) return;
      const nodes = Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
        (el) => isElementFocusable(el, container),
      );
      if (nodes.length === 0) {
        e.preventDefault();
        container.focus({ preventScroll: true });
        return;
      }
      const first = nodes[0]!;
      const last = nodes[nodes.length - 1]!;
      const cur = document.activeElement;
      // 桌面端非 [data-ss-pop] 弹层已由 Popover 捕获监听在边界自闭环，其内部 Tab 直接放行禁止误抢回弹窗；
      // 若为未阻止默认行为的外部 [data-ss-pop] 弹层，则在到达边界时回收焦点至当前模态框。
      const activePop =
        cur instanceof Element
          ? cur.closest<HTMLElement>("[data-mesh-popover], [data-ss-pop]")
          : null;
      if (activePop && !container.contains(cur) && !activePop.contains(container)) {
        if (!activePop.hasAttribute("data-ss-pop") && !activePop.querySelector("[data-ss-pop]")) {
          return;
        }
        const popNodes = getFocusableElements(activePop);
        if (popNodes.length > 0) {
          const popFirst = popNodes[0]!;
          const popLast = popNodes[popNodes.length - 1]!;
          if (e.shiftKey && !isAtFocusStartEdge(activePop, cur, popFirst, popNodes)) return;
          if (!e.shiftKey && cur !== popLast) return;
        }
        e.preventDefault();
        (e.shiftKey ? last : first).focus({ preventScroll: true });
        return;
      }
      if (e.shiftKey) {
        if (isAtFocusStartEdge(container, cur, first, nodes)) {
          e.preventDefault();
          last.focus({ preventScroll: true });
        }
      } else if (cur === last || !container.contains(cur)) {
        e.preventDefault();
        first.focus({ preventScroll: true });
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("keydown", onKeyDown);
      const idx = focusTrapStack.lastIndexOf(entry);
      const wasTop = idx >= 0 && idx === focusTrapStack.length - 1;
      if (idx >= 0) {
        if (!wasTop) {
          // 非栈顶弹窗提前卸载时把归还目标转交给上层弹窗，绝不从当前活跃顶层抢焦点。
          const above = focusTrapStack[idx + 1];
          if (above && (!above.prevFocus || container.contains(above.prevFocus))) {
            above.prevFocus = entry.prevFocus;
          }
        }
        focusTrapStack.splice(idx, 1);
      }
      // React StrictMode 模拟 unmount/remount（含 React 19 ref 临时置空）时容器仍在文档中且 active 未变，跳过归还防抢走子级 autoFocus 焦点。
      const isStrictRemount = activeRef.current && container.isConnected;
      if (!isStrictRemount && wasTop) {
        const shouldRestore = shouldRestoreRef.current ? shouldRestoreRef.current() : true;
        if (shouldRestore && canRestoreFocus(entry.prevFocus)) {
          entry.prevFocus.focus({ preventScroll: true });
        } else {
          const fallbackTop = focusTrapStack[focusTrapStack.length - 1];
          if (fallbackTop) {
            restoreFocus(fallbackTop.container);
          } else if (document.activeElement === document.body || document.activeElement === null) {
            const mainEl = document.querySelector<HTMLElement>('main, [role="main"]');
            if (mainEl && canRestoreFocus(mainEl)) {
              mainEl.focus({ preventScroll: true });
            }
          }
        }
      }
    };
  }, [containerRef, active]);
}
