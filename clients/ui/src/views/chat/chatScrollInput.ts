// 手势只改变跟随意图；测量、贴底与虚拟窗口坐标均由滚动控制器维护。
import { isEditableTarget } from "../../components/keys";
import { distBottom, type ChatScrollState } from "./chatWindow";

export const NEAR_BOTTOM = 90;
/** 折叠块展开时冒泡，避免增高触发贴底把刚展开的内容顶出视口上方。 */
const CHAT_RELEASE_STICK_EVENT = "mesh:release-stick";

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

/** 通知所属对话滚动容器释放本轮贴底，防止点击展开折叠块后被自动拽到底部。 */
export function releaseChatStick(target: EventTarget | null) {
  if (target instanceof HTMLElement) {
    target.dispatchEvent(new CustomEvent(CHAT_RELEASE_STICK_EVENT, { bubbles: true }));
  }
}

/** 沿父链检查至滚动容器边界，若存在可继续向上滚的嵌套子容器，则不抢占触发顶部翻页。 */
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
    onExpandSettled: (box: HTMLDivElement) => void;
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
    if (e.deltaY < 0 && el.scrollTop > 0) {
      unlockStick();
    } else if (
      e.deltaY < 0 &&
      el.scrollTop <= 0 &&
      Math.abs(e.deltaY) > Math.abs(e.deltaX) &&
      !hasScrollableUpAncestor(e.target, el)
    ) {
      abortJump();
      handlers.onPullTopLoadEarlier();
    } else {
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
    // 手指向下拖动超过防抖阈值（12px）即视为向上翻阅历史，释放贴底同时避免轻触抖动误取消自动跟随。
    if (dy > 12 && el.scrollTop > 0) {
      s.touch = "scrolled";
      unlockStick();
    } else if (
      el.scrollTop <= 0 &&
      dy > 24 &&
      dy > Math.abs(dx) * 1.2 &&
      !s.topPullFired &&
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
    const pin = s.touch === "deferred" && s.stick;
    s.touch = "idle";
    if (pin) handlers.followBottom(el);
  };
  // 切后台或失焦可能吞掉 touchend，及时复位触控态避免贴底跟随永久挂起。
  const onTouchInterrupt = () => {
    if (document.hidden || s.touch !== "idle") onTouchEnd();
  };
  const armSkipPin = () => {
    s.skipPin = true;
    if (s.skipRaf !== null) window.cancelAnimationFrame(s.skipRaf);
    s.skipRaf = window.requestAnimationFrame(() => {
      s.skipRaf = window.requestAnimationFrame(() => {
        s.skipRaf = null;
        s.skipPin = false;
        // 展开长卡片若确实把内容顶出视口底部，正式释放贴底态，防止后续流式/计时器重排把展开内容拽飞。
        handlers.onExpandSettled(el);
      });
    });
  };
  el.addEventListener(CHAT_RELEASE_STICK_EVENT, armSkipPin, winOpts);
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
    s.skipRaf = null;
    s.skipPin = false;
  };
}
