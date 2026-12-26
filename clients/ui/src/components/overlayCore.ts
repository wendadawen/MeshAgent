// 浮层核心原语：Escape 优先级栈、触摸防穿透、视口钳位重定位、焦点陷阱与窄屏抽屉媒体查询。

import { useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { observeElementResize } from "./asyncHooks";
import { isNativeImeEvent } from "./keys";

export const POP_MARGIN = 8;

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

const FOCUSABLE_SELECTOR =
  'button:not(:disabled), [href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled), [tabindex]:not([tabindex="-1"])';

interface FocusTrapEntry {
  container: HTMLElement;
  prevFocus: Element | null;
}

const focusTrapStack: FocusTrapEntry[] = [];

function restoreFocus(el: Element | null) {
  if (el instanceof HTMLElement && el.isConnected) {
    el.focus({ preventScroll: true });
  }
}

/** 过滤 hidden / [inert] / display:none / visibility:hidden 不可见节点，兼容无布局引擎的测试环境。 */
function isElementFocusable(el: HTMLElement, boundary: HTMLElement): boolean {
  if (el.tabIndex < 0) return false;
  if (el.closest("[hidden], [inert]")) return false;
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
      if (e.shiftKey) {
        if (cur === first || !container.contains(cur) || cur === container) {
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
      if (
        !isStrictRemount &&
        wasTop &&
        (shouldRestoreRef.current ? shouldRestoreRef.current() : true)
      ) {
        if (entry.prevFocus instanceof HTMLElement && entry.prevFocus.isConnected) {
          restoreFocus(entry.prevFocus);
        } else {
          const fallbackTop = focusTrapStack[focusTrapStack.length - 1];
          if (fallbackTop) restoreFocus(fallbackTop.container);
        }
      }
    };
  }, [containerRef, active]);
}
