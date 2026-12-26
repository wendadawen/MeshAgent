// 手势只改变跟随意图；测量、贴底与虚拟窗口坐标均由滚动控制器维护。
import { isEditableTarget } from "../../components/keys";
import { BOTTOM_EPSILON, distBottom, type ChatScrollState } from "./chatWindow";

export const NEAR_BOTTOM = 90;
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

/** 沿父链检查至滚动容器边界，若存在可继续向上滚的嵌套子容器，则不抢占外层断底或顶部翻页。 */
function hasScrollableUpAncestor(target: EventTarget | null, boundary: HTMLElement): boolean {
  let node =
    target instanceof HTMLElement ? target : target instanceof Node ? target.parentElement : null;
  while (node && node !== boundary) {
    if (node.scrollHeight > node.clientHeight && node.scrollTop > 0) {
      const oy = window.getComputedStyle(node).overflowY;
      if (oy === "auto" || oy === "scroll") return true;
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

  const abortJump = () => {
    if (!s.jumping) return;
    s.jumping = false;
    if (distBottom(el) >= NEAR_BOTTOM) s.stick = false;
  };
  const unlockStick = () => {
    const wasStick = s.stick;
    s.jumping = s.stick = false;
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
    s.touchX = null;
    s.touchY = null;
    s.touchStartTop = null;
    s.topPullFired = false;
    if (s.touch === "idle") return;
    // 若触摸结束时滚动位置已明显上移（如快速甩动尚未超过 12px 阈值），松手绝不反手钉底打断惯性。
    const movedUp = startTop !== null && el.scrollTop < startTop - 2;
    if (movedUp) {
      s.touch = "idle";
      unlockStick();
      return;
    }
    const deferred = s.touch === "deferred" && s.stick;
    s.touch = "idle";
    if (!deferred) return;
    // 按住阅读期间若流式已把底部拉开超过 2 倍贴底容差，柔和释放贴底并提示新消息，避免突兀拽底。
    if (distBottom(el) > BOTTOM_EPSILON * 2) {
      handlers.onTouchDeferredRelease(el);
    } else {
      handlers.followBottom(el);
    }
  };
  // 切后台或失焦可能吞掉 touchend，及时复位触控态避免贴底跟随永久挂起。
  const onTouchInterrupt = () => {
    if (document.hidden || s.touch !== "idle") onTouchEnd();
  };
  const onReleaseStick = (e: Event) => {
    const { trigger, container } = readRevealDetail(e);
    if (expandWasStick === null) expandWasStick = s.stick;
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
    if (s.collapseRaf !== null) window.cancelAnimationFrame(s.collapseRaf);
    s.collapseRaf = window.requestAnimationFrame(() => {
      s.collapseRaf = null;
      handlers.onAnchorCollapse(el, trigger, container);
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
    if (s.skipRaf !== null) window.cancelAnimationFrame(s.skipRaf);
    if (s.collapseRaf !== null) window.cancelAnimationFrame(s.collapseRaf);
    s.skipRaf = null;
    s.collapseRaf = null;
    s.skipPin = false;
    expandWasStick = null;
  };
}
