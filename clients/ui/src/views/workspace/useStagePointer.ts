// 网页实况指针拖拽与失焦收口 Hook：处理左中右键点击/多击/节流移动/指针捕获，并在窗口失焦时向远端补发 mouse_up。

import {
  type PointerEvent as ReactPointerEvent,
  type RefObject,
  useCallback,
  useEffect,
  useRef,
} from "react";
import type { WebCdpInputEvent } from "../../protocol";
import { mapStagePoint, pointerButtonSpec, type StageZoomState } from "./webViewport";

interface ActiveDrag {
  tabId: string;
  pointerId: number;
  buttonCode: number;
  button: "left" | "middle" | "right";
  mask: number;
  clickCount: number;
  lastPoint: { x: number; y: number };
}

type BoundaryInput = Extract<WebCdpInputEvent, { kind: "mouse_down" | "mouse_up" }>;

export function useStagePointer(opts: {
  hasFrame: boolean;
  attachedTabRef: RefObject<string | null>;
  frameSizeRef: RefObject<{ width: number; height: number }>;
  zoomRef: RefObject<StageZoomState>;
  focusImeAt: (clientX: number, clientY: number) => void;
  pushMove: (tabId: string, x: number, y: number, buttons: number) => void;
  enqueueBoundary: (tabId: string, input: BoundaryInput) => void;
}) {
  const { hasFrame, attachedTabRef, frameSizeRef, zoomRef, focusImeAt, pushMove, enqueueBoundary } =
    opts;
  const activeDragRef = useRef<ActiveDrag | null>(null);
  const lastMoveAtRef = useRef(0);
  const lastClickRef = useRef<{
    time: number;
    x: number;
    y: number;
    button: string;
    count: number;
  } | null>(null);

  const clearDragState = useCallback(() => {
    activeDragRef.current = null;
  }, []);

  const resetPointerState = useCallback(() => {
    activeDragRef.current = null;
    lastClickRef.current = null;
    lastMoveAtRef.current = 0;
  }, []);

  // 窗口失焦时补发远端 mouse_up 并清理本地拖拽态，避免切回后远端页面持续卡在按下/拖选状态。
  useEffect(() => {
    const clearDragOnBlur = () => {
      const drag = activeDragRef.current;
      if (!drag) return;
      activeDragRef.current = null;
      const id = attachedTabRef.current;
      if (!id || drag.tabId !== id) return;
      enqueueBoundary(id, {
        kind: "mouse_up",
        x: drag.lastPoint.x,
        y: drag.lastPoint.y,
        button: drag.button,
        click_count: drag.clickCount,
      });
    };
    window.addEventListener("blur", clearDragOnBlur);
    return () => window.removeEventListener("blur", clearDragOnBlur);
  }, [attachedTabRef, enqueueBoundary]);

  const pointAt = (el: HTMLElement, x: number, y: number) =>
    mapStagePoint(el, x, y, frameSizeRef.current, zoomRef.current);

  const handlePointerDown = (e: ReactPointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch" || !hasFrame) return;
    const id = attachedTabRef.current;
    if (!id) return;
    // 已有按键拖拽在途时忽略第二按键按下，避免覆盖单槽丢失原按键 mouse_up。
    if (activeDragRef.current) return;
    const pt = pointAt(e.currentTarget, e.clientX, e.clientY);
    if (!pt) return;
    e.preventDefault();
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {
      // 某些合成指针事件不支持 capture
    }
    focusImeAt(e.clientX, e.clientY);

    const { button, mask } = pointerButtonSpec(e.button);
    const now = Date.now();
    const prev = lastClickRef.current;
    const isMulti =
      prev &&
      prev.button === button &&
      now - prev.time < 420 &&
      Math.hypot(e.clientX - prev.x, e.clientY - prev.y) < 8;
    const clickCount = isMulti ? Math.min(3, prev.count + 1) : 1;
    lastClickRef.current = { time: now, x: e.clientX, y: e.clientY, button, count: clickCount };
    activeDragRef.current = {
      tabId: id,
      pointerId: e.pointerId,
      buttonCode: e.button,
      button,
      mask,
      clickCount,
      lastPoint: pt,
    };
    lastMoveAtRef.current = now;
    enqueueBoundary(id, {
      kind: "mouse_down",
      x: pt.x,
      y: pt.y,
      button,
      click_count: clickCount,
    });
  };

  const handlePointerMove = (e: ReactPointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch" || !hasFrame) return;
    const id = attachedTabRef.current;
    if (!id) return;
    const drag = activeDragRef.current;
    if (drag && drag.tabId !== id) {
      activeDragRef.current = null;
      return;
    }
    const pt = pointAt(e.currentTarget, e.clientX, e.clientY);
    // 捕获失败或在画布外松开导致 pointermove 时 buttons=0，立即补发 mouse_up 收口拖拽态。
    if (drag && e.buttons === 0) {
      activeDragRef.current = null;
      try {
        if (e.currentTarget.hasPointerCapture(drag.pointerId)) {
          e.currentTarget.releasePointerCapture(drag.pointerId);
        }
      } catch {
        // 忽略已自动释放的捕获
      }
      const releasePt = pt ?? drag.lastPoint;
      enqueueBoundary(id, {
        kind: "mouse_up",
        x: releasePt.x,
        y: releasePt.y,
        button: drag.button,
        click_count: drag.clickCount,
      });
      return;
    }
    const now = Date.now();
    const minInterval = drag ? 24 : 50;
    if (now - lastMoveAtRef.current < minInterval) return;
    if (!pt) return;
    lastMoveAtRef.current = now;
    if (drag) drag.lastPoint = pt;
    const buttons = drag ? e.buttons : 0;
    pushMove(id, pt.x, pt.y, buttons);
  };

  const finishPointerDrag = (e: ReactPointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch" || !hasFrame) return;
    const drag = activeDragRef.current;
    if (!drag || drag.pointerId !== e.pointerId) return;
    if (e.type === "pointerup" && e.button !== drag.buttonCode) return;
    activeDragRef.current = null;
    try {
      if (e.currentTarget.hasPointerCapture(e.pointerId)) {
        e.currentTarget.releasePointerCapture(e.pointerId);
      }
    } catch {
      // 忽略已自动释放的捕获
    }
    const id = attachedTabRef.current;
    if (!id || drag.tabId !== id) return;
    const pt = pointAt(e.currentTarget, e.clientX, e.clientY) ?? drag.lastPoint;
    enqueueBoundary(id, {
      kind: "mouse_up",
      x: pt.x,
      y: pt.y,
      button: drag.button,
      click_count: drag.clickCount,
    });
  };

  return {
    clearDragState,
    resetPointerState,
    pointerHandlers: {
      onPointerDown: handlePointerDown,
      onPointerMove: handlePointerMove,
      onPointerUp: finishPointerDrag,
      onPointerCancel: finishPointerDrag,
      onLostPointerCapture: finishPointerDrag,
    },
  };
}
