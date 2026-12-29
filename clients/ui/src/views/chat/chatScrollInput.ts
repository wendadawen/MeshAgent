// 手势只改变跟随意图；测量、贴底与虚拟窗口坐标均由滚动控制器维护。
import { isEditableTarget } from "../../components/keys";
import {
  ANCHOR_BOTTOM_GAP,
  ANCHOR_TOP_GAP,
  BOTTOM_EPSILON,
  distBottom,
  type ChatScrollOptions,
  type ChatScrollState,
} from "./chatWindow";

export const NEAR_BOTTOM = 90;
export const SHOW_JUMP = 280;
export const TOP_LOAD_THRESHOLD = 180;
export const TOP_LOAD_COOLDOWN_MS = 250;
export const AUTO_FILL_MARGIN = NEAR_BOTTOM + 24;
/** 内容不足一屏时连续自动续拉历史页的上限（滚动、手动拉取或满屏时重置）。 */
export const MAX_AUTO_FILL_PAGES = 8;

export const prefersReducedMotion = () =>
  typeof window !== "undefined" &&
  typeof window.matchMedia === "function" &&
  window.matchMedia("(prefers-reduced-motion: reduce)").matches;

/** 按视口高度计算回底胶囊迟滞显隐阈值，杜绝在单一像素线上反复闪烁。 */
export function getPillThresholds(clientHeight: number): { showAt: number; hideAt: number } {
  const showAt =
    clientHeight > 0 ? Math.min(280, Math.max(160, Math.round(clientHeight * 0.45))) : 220;
  return { showAt, hideAt: Math.round(showAt * 0.55) };
}

/** 判断当前时间线是否满足不足一屏时自动续拉更早历史的前置条件（单一真源）。 */
export function canAutoFillTimeline(opts: ChatScrollOptions): boolean {
  return Boolean(
    opts.loaded &&
    (opts.visible ?? true) &&
    (opts.connected ?? true) &&
    !opts.loadEarlierFailed &&
    opts.firstSeq !== null &&
    opts.hasMore &&
    !opts.loadingMore,
  );
}

/** 校验并占用一次不足一屏自动补页额度；满屏时重置计数，超限或同键重入时返回 false。 */
export function consumeAutoFillSlot(
  s: ChatScrollState,
  box: HTMLDivElement,
  cur: ChatScrollOptions,
): boolean {
  if (!canAutoFillTimeline(cur) || box.clientHeight <= 0) return false;
  if (box.scrollHeight > box.clientHeight + AUTO_FILL_MARGIN) {
    s.autoFillPages = 0;
    return false;
  }
  const fillKey = `${cur.firstSeq}:${cur.entries.length}`;
  if (s.lastAutoFillKey === fillKey || s.autoFillPages >= MAX_AUTO_FILL_PAGES) return false;
  s.lastAutoFillKey = fillKey;
  s.autoFillPages += 1;
  return true;
}

/** 取消所有挂起的滚动/抑制 rAF 与跳底/冷却超时句柄，确保组件卸载零泄漏。 */
export function cancelScrollRafs(s: ChatScrollState) {
  for (const id of [
    s.followRaf,
    s.windowRaf,
    s.resizeRaf,
    s.skipRaf,
    s.collapseRaf,
    s.suppressFollowRaf,
  ]) {
    if (id !== null) window.cancelAnimationFrame(id);
  }
  if (s.suppressTopTimer !== null) window.clearTimeout(s.suppressTopTimer);
  if (s.jumpTimer !== null) window.clearTimeout(s.jumpTimer);
  Object.assign(s, {
    followRaf: null,
    windowRaf: null,
    resizeRaf: null,
    skipRaf: null,
    collapseRaf: null,
    suppressFollowRaf: null,
    suppressTopTimer: null,
    jumpTimer: null,
  });
}

export { ANCHOR_BOTTOM_GAP, ANCHOR_TOP_GAP };
/** 折叠块展开时冒泡，暂缓盲目贴底并在 1 帧布局提交后柔和露出展开内容。 */
const CHAT_RELEASE_STICK_EVENT = "mesh:release-stick";
/** 折叠长块收起时冒泡，若触发头落到视口上沿之外则轻轻拉回安全顶线。 */
const CHAT_ANCHOR_COLLAPSE_EVENT = "mesh:anchor-collapse";

interface ChatRevealEventDetail {
  trigger: HTMLElement | null;
  container: HTMLElement | null;
}

const SCROLL_KEYS = new Set([
  "PageUp",
  "PageDown",
  "Home",
  "End",
  "ArrowUp",
  "ArrowDown",
  " ",
  "Space",
]);

/** 通知所属对话滚动容器：展开折叠块时暂缓贴底，待 1 帧后柔和露出展开区且不顶飞触发头。 */
export function releaseChatStick(target: EventTarget | null, container?: HTMLElement | null): void {
  if (target instanceof HTMLElement) {
    target.dispatchEvent(
      new CustomEvent<ChatRevealEventDetail>(CHAT_RELEASE_STICK_EVENT, {
        bubbles: true,
        detail: { trigger: target, container: container ?? null },
      }),
    );
  }
}

/** 通知所属对话滚动容器：收起长块后若触发头高于视口安全顶线，拉回安全顶线避免丢位。 */
export function anchorChatCollapse(
  target: EventTarget | null,
  container?: HTMLElement | null,
): void {
  if (target instanceof HTMLElement) {
    target.dispatchEvent(
      new CustomEvent<ChatRevealEventDetail>(CHAT_ANCHOR_COLLAPSE_EVENT, {
        bubbles: true,
        detail: { trigger: target, container: container ?? null },
      }),
    );
  }
}

function readRevealDetail(e: Event): ChatRevealEventDetail {
  const raw = (e as CustomEvent<Partial<ChatRevealEventDetail> | null>).detail;
  const trigger =
    raw?.trigger instanceof HTMLElement
      ? raw.trigger
      : e.target instanceof HTMLElement
        ? e.target
        : null;
  const container = raw?.container instanceof HTMLElement ? raw.container : null;
  return { trigger, container };
}

/** 沿父链检查至滚动容器边界，若存在可继续向上滚的嵌套子容器或包含滚链屏障（overscroll-behavior-y: contain/none），则不抢占外层断底或顶部翻页。 */
function hasScrollableUpAncestor(target: EventTarget | null, boundary: HTMLElement): boolean {
  let node =
    target instanceof HTMLElement ? target : target instanceof Node ? target.parentElement : null;
  while (node && node !== boundary) {
    if (node.scrollHeight > node.clientHeight) {
      const style = window.getComputedStyle(node);
      const oy = style.overflowY;
      if (oy === "auto" || oy === "scroll") {
        if (node.scrollTop > 0) return true;
        const oby = style.overscrollBehaviorY;
        if (oby === "contain" || oby === "none") return true;
      }
    }
    node = node.parentElement;
  }
  return false;
}

export function bindChatScrollInput(
  el: HTMLDivElement,
  s: ChatScrollState,
  handlers: {
    interact: () => void;
    releaseFocus: () => void;
    syncWindowTop: (box: HTMLDivElement) => void;
    followBottom: (box: HTMLDivElement) => void;
    settleJump: (box: HTMLDivElement) => void;
    onRevealExpand: (
      box: HTMLDivElement,
      trigger: HTMLElement | null,
      container: HTMLElement | null,
      wasStick: boolean,
    ) => void;
    onAnchorCollapse: (
      box: HTMLDivElement,
      trigger: HTMLElement | null,
      container: HTMLElement | null,
      restoreStick: boolean,
    ) => void;
    onTouchDeferredRelease: (box: HTMLDivElement) => void;
    onPullTopLoadEarlier: () => void;
  },
) {
  const ac = new AbortController();
  const winOpts = { passive: true, signal: ac.signal };
  const on = <K extends keyof HTMLElementEventMap>(
    type: K,
    fn: (e: HTMLElementEventMap[K]) => void,
    capture = false,
  ) => el.addEventListener(type, fn, { ...winOpts, capture });
  const releaseFocus = handlers.releaseFocus;
  let expandWasStick: boolean | null = null;
  let expandedFromStick = new WeakSet<HTMLElement>();
  let touchMovedVertically = false;

  const cancelCollapseRaf = () => {
    if (s.collapseRaf !== null) {
      window.cancelAnimationFrame(s.collapseRaf);
      s.collapseRaf = null;
    }
  };
  const cancelSkipRaf = () => {
    if (s.skipRaf !== null) {
      window.cancelAnimationFrame(s.skipRaf);
      s.skipRaf = null;
    }
    s.skipPin = false;
    expandWasStick = null;
  };
  const abortJump = () => {
    if (!s.jumping) return;
    s.jumping = false;
    if (distBottom(el) >= NEAR_BOTTOM) s.stick = false;
  };
  const unlockStick = () => {
    const wasStick = s.stick;
    s.jumping = s.stick = false;
    if (expandWasStick !== null) expandWasStick = false;
    expandedFromStick = new WeakSet<HTMLElement>();
    cancelCollapseRaf();
    if (wasStick) handlers.syncWindowTop(el);
  };
  const onWheel = (e: WheelEvent) => {
    handlers.interact();
    releaseFocus();
    const verticalUp = e.deltaY < -4 && Math.abs(e.deltaY) > Math.abs(e.deltaX);
    if (verticalUp && el.scrollTop > 0 && !hasScrollableUpAncestor(e.target, el)) {
      unlockStick();
    } else if (
      verticalUp &&
      el.scrollTop <= 0 &&
      !s.suppressTopLoad &&
      !hasScrollableUpAncestor(e.target, el)
    ) {
      abortJump();
      handlers.onPullTopLoadEarlier();
    } else if (Math.abs(e.deltaY) > Math.abs(e.deltaX) && Math.abs(e.deltaY) > 4) {
      abortJump();
    }
  };
  const onTouchStart = (e: TouchEvent) => {
    handlers.interact();
    releaseFocus();
    if (e.touches && e.touches.length > 1) {
      s.touchX = null;
      s.touchY = null;
      s.topPullFired = true;
      abortJump();
      return;
    }
    s.touch = "hold";
    s.touchX = e.touches?.[0]?.clientX ?? null;
    s.touchY = e.touches?.[0]?.clientY ?? null;
    s.touchStartTop = el.scrollTop;
    s.topPullFired = false;
    touchMovedVertically = false;
    abortJump();
  };
  const onTouchMove = (e: TouchEvent) => {
    if (s.touch === "idle" || s.touchY === null) return;
    if (e.touches.length !== 1) {
      s.touchX = null;
      s.touchY = null;
      s.topPullFired = true;
      return;
    }
    const touch = e.touches[0];
    const y = touch?.clientY;
    if (typeof y !== "number") return;
    const dy = y - s.touchY;
    const dx =
      s.touchX !== null && typeof touch?.clientX === "number" ? touch.clientX - s.touchX : 0;
    const verticalDown = dy > 12 && dy > Math.abs(dx) * 1.2;
    if (dy > 4 && dy > Math.abs(dx)) touchMovedVertically = true;
    // 仅垂直向下拖动超阈值且非嵌套子滚动时释放贴底，避免横向滑宽表/代码块误断跟底。
    if (verticalDown && el.scrollTop > 0 && !hasScrollableUpAncestor(e.target, el)) {
      s.touch = "scrolled";
      unlockStick();
    } else if (
      el.scrollTop <= 0 &&
      dy > 24 &&
      dy > Math.abs(dx) * 1.2 &&
      !s.topPullFired &&
      !s.suppressTopLoad &&
      !hasScrollableUpAncestor(e.target, el)
    ) {
      s.topPullFired = true;
      handlers.onPullTopLoadEarlier();
    }
  };
  const onTouchEnd = () => {
    const startTop = s.touchStartTop;
    const movedFinger = touchMovedVertically;
    touchMovedVertically = false;
    s.touchX = null;
    s.touchY = null;
    s.touchStartTop = null;
    s.topPullFired = false;
    if (s.touch === "idle") return;
    const deferred = s.touch === "deferred" && s.stick;
    const scrolled = s.touch === "scrolled";
    s.touch = "idle";
    if (deferred) {
      // 按住阅读期间若流式已把底部拉开超过 2 倍贴底容差，柔和释放贴底并提示新消息，绝不因虚拟垫片微漂误吞胶囊。
      if (distBottom(el) > BOTTOM_EPSILON * 2) {
        handlers.onTouchDeferredRelease(el);
      } else {
        handlers.followBottom(el);
      }
      return;
    }
    if (scrolled) {
      unlockStick();
      return;
    }
    // 仅在检测到手指真实向下拖动或明显惯性上甩时释放贴底，避免虚拟垫片微漂误判为上滑甩动。
    const movedUp = startTop !== null && el.scrollTop < startTop - (movedFinger ? 2 : 24);
    if (movedUp) {
      unlockStick();
    }
  };
  // 切后台或失焦可能吞掉 touchend，及时复位触控态避免贴底跟随永久挂起。
  const onTouchInterrupt = () => {
    if (document.hidden || s.touch !== "idle") onTouchEnd();
  };
  const onReleaseStick = (e: Event) => {
    const { trigger, container } = readRevealDetail(e);
    cancelCollapseRaf();
    if (expandWasStick === null) expandWasStick = s.stick;
    if (expandWasStick && trigger) expandedFromStick.add(trigger);
    s.skipPin = true;
    if (s.skipRaf !== null) window.cancelAnimationFrame(s.skipRaf);
    s.skipRaf = window.requestAnimationFrame(() => {
      const wasStick = expandWasStick ?? s.stick;
      expandWasStick = null;
      s.skipRaf = null;
      s.skipPin = false;
      handlers.onRevealExpand(el, trigger, container, wasStick);
    });
  };
  const onAnchorCollapse = (e: Event) => {
    const { trigger, container } = readRevealDetail(e);
    const shouldRestore = trigger ? expandedFromStick.delete(trigger) : false;
    cancelSkipRaf();
    cancelCollapseRaf();
    s.collapseRaf = window.requestAnimationFrame(() => {
      s.collapseRaf = null;
      handlers.onAnchorCollapse(el, trigger, container, shouldRestore);
    });
  };
  el.addEventListener(CHAT_RELEASE_STICK_EVENT, onReleaseStick, winOpts);
  el.addEventListener(CHAT_ANCHOR_COLLAPSE_EVENT, onAnchorCollapse, winOpts);
  on("wheel", onWheel, true);
  on("touchstart", onTouchStart, true);
  on("touchmove", onTouchMove, true);
  window.addEventListener("touchend", onTouchEnd, winOpts);
  window.addEventListener("touchcancel", onTouchEnd, winOpts);
  window.addEventListener("blur", onTouchInterrupt, winOpts);
  document.addEventListener("visibilitychange", onTouchInterrupt, winOpts);
  on("pointerdown", () => (releaseFocus(), abortJump()));
  on("keydown", (e) => {
    if (
      !e.defaultPrevented &&
      !isEditableTarget(e.target) &&
      (SCROLL_KEYS.has(e.key) || e.code === "Space")
    ) {
      releaseFocus();
    }
    abortJump();
  });
  on("scrollend", () => {
    if (!s.jumping) return;
    handlers.settleJump(el);
  });
  return () => {
    ac.abort();
    cancelSkipRaf();
    cancelCollapseRaf();
    expandedFromStick = new WeakSet<HTMLElement>();
  };
}
