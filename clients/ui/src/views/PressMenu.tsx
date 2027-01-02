// 快捷菜单：桌面右键、手机长按松手弹出；长按后移动则交给拖动或滚动。

import {
  useEffect,
  useRef,
  useState,
  type MouseEvent as ReactMouseEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import { tapFeedback } from "../components/haptics";
import { Popover, suppressNextClick } from "../components/overlays";
import { useDismiss } from "./hooks";

export const LONG_PRESS_MS = 400;
export const TOUCH_MOVE_PX = 8;

export function usePressMenu() {
  const [open, setOpen] = useState(false);
  const pressRef = useRef<(() => void) | null>(null);
  useEffect(() => () => pressRef.current?.(), []);

  const onPointerDown = (down: ReactPointerEvent) => {
    pressRef.current?.();
    if (down.pointerType !== "touch") return;
    const { pointerId, clientX, clientY } = down;
    const ac = new AbortController();
    const options = { capture: true, signal: ac.signal };
    let held = false;
    const timer = window.setTimeout(() => {
      held = true;
      tapFeedback();
    }, LONG_PRESS_MS);
    const stop = () => {
      window.clearTimeout(timer);
      ac.abort();
      pressRef.current = null;
    };
    pressRef.current = stop;
    window.addEventListener(
      "pointermove",
      (e) => {
        if (e.pointerId !== pointerId) return;
        if (Math.hypot(e.clientX - clientX, e.clientY - clientY) > TOUCH_MOVE_PX) stop();
      },
      options,
    );
    window.addEventListener("pointercancel", stop, options);
    window.addEventListener(
      "pointerup",
      (e) => {
        if (e.pointerId !== pointerId) return;
        stop();
        if (!held) return;
        suppressNextClick(e);
        setOpen(true);
      },
      options,
    );
  };

  const onContextMenu = (e: ReactMouseEvent) => {
    e.preventDefault();
    // 手指还按着时系统也会派发右键事件，等松手再弹。
    if (!pressRef.current) setOpen(true);
  };

  return { open, setOpen, bind: { onPointerDown, onContextMenu } };
}

/** 菜单内上下键与首尾键移动焦点。 */
export function handleMenuKeyNav(e: globalThis.KeyboardEvent) {
  if (e.key !== "ArrowDown" && e.key !== "ArrowUp" && e.key !== "Home" && e.key !== "End") return;
  const root = e.currentTarget;
  if (!(root instanceof HTMLElement)) return;
  const items = Array.from(
    root.querySelectorAll<HTMLButtonElement>('[role^="menuitem"]:not(:disabled)'),
  );
  if (items.length === 0) return;
  e.preventDefault();
  const idx = items.indexOf(document.activeElement as HTMLButtonElement);
  let nextIdx = 0;
  if (e.key === "ArrowDown") nextIdx = idx < 0 ? 0 : (idx + 1) % items.length;
  else if (e.key === "ArrowUp")
    nextIdx = idx < 0 ? items.length - 1 : (idx - 1 + items.length) % items.length;
  else if (e.key === "End") nextIdx = items.length - 1;
  items[nextIdx]?.focus({ preventScroll: true });
}

export function PressMenu(props: {
  title: string;
  label: string;
  onClose: () => void;
  children: ReactNode;
}) {
  const popRef = useRef<HTMLDivElement>(null);
  useDismiss(popRef, true, props.onClose, popRef);
  // Popover 初始聚焦外层容器，方向键必须在容器本身监听。
  useEffect(() => {
    const pop = popRef.current;
    if (!pop) return;
    pop.addEventListener("keydown", handleMenuKeyNav);
    return () => pop.removeEventListener("keydown", handleMenuKeyNav);
  }, []);
  return (
    <Popover
      placement="below-start"
      mobileSheet
      sheetTitle={props.title}
      contentRef={popRef}
      onDismiss={props.onClose}
    >
      <div role="menu" aria-label={props.label}>
        {props.children}
      </div>
    </Popover>
  );
}
