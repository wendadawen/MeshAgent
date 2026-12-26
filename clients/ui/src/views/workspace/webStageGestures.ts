// 网页画布手势与滚轮绑定：60Hz rAF 合并滚轮、移动端双指缩放平移与单指滚页/点击。

import type { RefObject } from "react";
import type { WebCdpInputEvent } from "../../protocol";
import {
  clampStageZoom,
  computePinchZoom,
  IDENTITY_ZOOM,
  mapStagePoint,
  startPinchGesture,
  startSingleTouchGesture,
  type StageZoomState,
  type TouchGesture,
} from "./webViewport";

interface StageGestureDeps {
  canvas: HTMLCanvasElement;
  attachedTabRef: RefObject<string | null>;
  frameSizeRef: RefObject<{ width: number; height: number }>;
  zoomRef: RefObject<StageZoomState>;
  lastTapAtRef: RefObject<number>;
  setZoomPercent: (pct: number) => void;
  drawFrame: (interactive?: boolean) => void;
  pushWheel: (tabId: string, x: number, y: number, dx: number, dy: number) => void;
  sendInput: (tabId: string, input: WebCdpInputEvent, report?: boolean) => void;
}

export function bindStageGestures(deps: StageGestureDeps): () => void {
  const {
    canvas,
    attachedTabRef,
    frameSizeRef,
    zoomRef,
    lastTapAtRef,
    setZoomPercent,
    drawFrame,
    pushWheel,
    sendInput,
  } = deps;
  let rafId = 0;
  let drawRafId = 0;
  let pendingTabId: string | null = null;
  let pendingDx = 0;
  let pendingDy = 0;
  let pendingX = 0;
  let pendingY = 0;
  let gesture: TouchGesture | null = null;
  let lastTapPos: { x: number; y: number } | null = null;

  const scheduleInteractiveDraw = () => {
    if (drawRafId) return;
    drawRafId = window.requestAnimationFrame(() => {
      drawRafId = 0;
      drawFrame(true);
    });
  };

  const flushWheel = () => {
    rafId = 0;
    const tabId = pendingTabId;
    const dx = Math.round(pendingDx);
    const dy = Math.round(pendingDy);
    pendingTabId = null;
    pendingDx = 0;
    pendingDy = 0;
    if (!tabId || attachedTabRef.current !== tabId || (dx === 0 && dy === 0)) return;
    pushWheel(tabId, pendingX, pendingY, dx, dy);
  };

  const scheduleWheel = (tabId: string, x: number, y: number, dx: number, dy: number) => {
    if (pendingTabId && pendingTabId !== tabId) {
      pendingDx = 0;
      pendingDy = 0;
    }
    pendingTabId = tabId;
    pendingX = x;
    pendingY = y;
    pendingDx += dx;
    pendingDy += dy;
    if (!rafId) rafId = window.requestAnimationFrame(flushWheel);
  };

  const onWheel = (e: WheelEvent) => {
    const id = attachedTabRef.current;
    if (!id) return;
    const pt = mapStagePoint(canvas, e.clientX, e.clientY, frameSizeRef.current, zoomRef.current);
    if (!pt) return;
    e.preventDefault();
    const unit = e.deltaMode === 1 ? 32 : e.deltaMode === 2 ? 400 : 1;
    scheduleWheel(id, pt.x, pt.y, e.deltaX * unit, e.deltaY * unit);
  };

  const beginPinch = (a: Touch, b: Touch) => {
    gesture = startPinchGesture(
      attachedTabRef.current,
      canvas.getBoundingClientRect(),
      a,
      b,
      zoomRef.current,
    );
  };

  const onTouchStart = (e: TouchEvent) => {
    if (e.touches.length >= 2) {
      const a = e.touches[0];
      const b = e.touches[1];
      if (a && b) beginPinch(a, b);
      return;
    }
    const t = e.touches[0];
    if (t) gesture = startSingleTouchGesture(attachedTabRef.current, t, zoomRef.current);
  };

  const onTouchMove = (e: TouchEvent) => {
    const rect = canvas.getBoundingClientRect();
    if (e.touches.length >= 2) {
      const a = e.touches[0];
      const b = e.touches[1];
      if (!a || !b) return;
      if (e.cancelable) e.preventDefault();
      if (!gesture || gesture.mode !== "pinch") {
        beginPinch(a, b);
        return;
      }
      const clamped = computePinchZoom(rect, gesture, a, b);
      zoomRef.current = clamped;
      setZoomPercent(Math.round(clamped.scale * 100));
      scheduleInteractiveDraw();
      return;
    }
    const t = e.touches[0];
    if (!t || !gesture) return;
    if (gesture.mode === "pinch" || gesture.mode === "pinch-settled") {
      if (e.cancelable) e.preventDefault();
      return;
    }
    const stepX = t.clientX - gesture.lastX;
    const stepY = t.clientY - gesture.lastY;
    if (!gesture.moved && Math.hypot(t.clientX - gesture.startX, t.clientY - gesture.startY) <= 7) {
      return;
    }
    gesture.moved = true;
    gesture.lastX = t.clientX;
    gesture.lastY = t.clientY;
    if (e.cancelable) e.preventDefault();

    if (gesture.mode === "pan") {
      const cur = zoomRef.current;
      zoomRef.current = clampStageZoom(rect, cur.scale, cur.tx + stepX, cur.ty + stepY);
      scheduleInteractiveDraw();
      return;
    }
    const pt = mapStagePoint(canvas, t.clientX, t.clientY, frameSizeRef.current, zoomRef.current);
    if (pt && gesture.tabId && attachedTabRef.current === gesture.tabId) {
      scheduleWheel(gesture.tabId, pt.x, pt.y, -stepX * 1.6, -stepY * 1.6);
    }
  };

  const onTouchEnd = (e: TouchEvent) => {
    if (e.touches.length > 0) {
      if (gesture?.mode === "pinch") gesture.mode = "pinch-settled";
      return;
    }
    const g = gesture;
    gesture = null;
    if (rafId) {
      window.cancelAnimationFrame(rafId);
      flushWheel();
    }
    if (drawRafId) {
      window.cancelAnimationFrame(drawRafId);
      drawRafId = 0;
    }
    if (g && (g.mode === "pinch" || g.mode === "pinch-settled" || g.mode === "pan")) {
      drawFrame(false);
    }
    if (!g || g.moved || g.mode === "pinch" || g.mode === "pinch-settled") return;
    if (e.cancelable) e.preventDefault();
    const now = Date.now();
    // 缩放态双击复原同时要求时间 < 300ms 且位移 <= 36px，避免快速点按远处两按钮误重置缩放。
    const isCloseTap =
      lastTapPos !== null && Math.hypot(g.startX - lastTapPos.x, g.startY - lastTapPos.y) <= 36;
    if (zoomRef.current.scale > 1.02 && now - lastTapAtRef.current < 300 && isCloseTap) {
      lastTapAtRef.current = 0;
      lastTapPos = null;
      zoomRef.current = IDENTITY_ZOOM;
      setZoomPercent(100);
      drawFrame();
      return;
    }
    lastTapAtRef.current = now;
    lastTapPos = { x: g.startX, y: g.startY };
    if (!g.tabId || attachedTabRef.current !== g.tabId) return;
    const pt = mapStagePoint(canvas, g.startX, g.startY, frameSizeRef.current, zoomRef.current);
    if (pt) sendInput(g.tabId, { kind: "click", x: pt.x, y: pt.y, button: "left" });
  };

  const onTouchCancel = () => {
    gesture = null;
    pendingTabId = null;
    pendingDx = 0;
    pendingDy = 0;
    if (rafId) {
      window.cancelAnimationFrame(rafId);
      rafId = 0;
    }
    if (drawRafId) {
      window.cancelAnimationFrame(drawRafId);
      drawRafId = 0;
    }
  };

  canvas.addEventListener("wheel", onWheel, { passive: false });
  canvas.addEventListener("touchstart", onTouchStart, { passive: true });
  canvas.addEventListener("touchmove", onTouchMove, { passive: false });
  canvas.addEventListener("touchend", onTouchEnd, { passive: false });
  canvas.addEventListener("touchcancel", onTouchCancel, { passive: true });
  return () => {
    gesture = null;
    pendingTabId = null;
    pendingDx = 0;
    pendingDy = 0;
    if (rafId) window.cancelAnimationFrame(rafId);
    if (drawRafId) window.cancelAnimationFrame(drawRafId);
    canvas.removeEventListener("wheel", onWheel);
    canvas.removeEventListener("touchstart", onTouchStart);
    canvas.removeEventListener("touchmove", onTouchMove);
    canvas.removeEventListener("touchend", onTouchEnd);
    canvas.removeEventListener("touchcancel", onTouchCancel);
  };
}
