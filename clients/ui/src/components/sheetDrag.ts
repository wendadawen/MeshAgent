// 手机底部抽屉：按住顶部往下拖就关，跟手，松手前能反悔。

import { useEffect, useRef, type RefObject } from "react";

const CLOSE_RATIO = 0.3;
const FLICK_PX_PER_MS = 0.5;
const FLICK_MIN_PX = 24;

/** 只认抽屉顶部的横条与标题区，内容区照常滚动。 */
export function useSheetDrag(
  sheetRef: RefObject<HTMLElement | null>,
  onClose: (() => void) | undefined,
  enabled: boolean,
) {
  const close = useRef(onClose);
  close.current = onClose;
  const active = enabled && onClose !== undefined;
  useEffect(() => {
    const sheet = sheetRef.current;
    if (!sheet || !active) return;
    let start: { id: number; y: number } | null = null;
    let last = { y: 0, t: 0 };
    let speed = 0;
    const settle = () => {
      start = null;
      delete sheet.dataset.dragging;
      sheet.style.removeProperty("--sheet-y");
    };
    const finger = (e: TouchEvent) =>
      Array.from(e.changedTouches).find((t) => t.identifier === start?.id);
    const onStart = (e: TouchEvent) => {
      const t = e.touches[0];
      const head = e.target instanceof Element && e.target.closest("[data-sheet-head]") !== null;
      if (e.touches.length !== 1 || !t || !head) return settle();
      start = { id: t.identifier, y: t.clientY };
      last = { y: t.clientY, t: e.timeStamp };
      speed = 0;
    };
    const onMove = (e: TouchEvent) => {
      const t = finger(e);
      if (!start || !t) return;
      if (e.cancelable) e.preventDefault();
      const elapsed = e.timeStamp - last.t;
      if (elapsed > 0) speed = (t.clientY - last.y) / elapsed;
      last = { y: t.clientY, t: e.timeStamp };
      sheet.dataset.dragging = "";
      sheet.style.setProperty("--sheet-y", `${Math.max(0, Math.round(t.clientY - start.y))}px`);
    };
    const onEnd = (e: TouchEvent) => {
      const t = finger(e);
      if (!start || !t) return;
      const down = t.clientY - start.y;
      const flick = down > FLICK_MIN_PX && speed > FLICK_PX_PER_MS && e.timeStamp - last.t < 80;
      settle();
      if (flick || down > sheet.clientHeight * CLOSE_RATIO) close.current?.();
    };
    sheet.addEventListener("touchstart", onStart, { passive: true });
    sheet.addEventListener("touchmove", onMove, { passive: false });
    sheet.addEventListener("touchend", onEnd);
    sheet.addEventListener("touchcancel", settle);
    return () => {
      settle();
      sheet.removeEventListener("touchstart", onStart);
      sheet.removeEventListener("touchmove", onMove);
      sheet.removeEventListener("touchend", onEnd);
      sheet.removeEventListener("touchcancel", settle);
    };
  }, [sheetRef, active]);
}
