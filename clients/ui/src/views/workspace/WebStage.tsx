// 网页实况视网膜画布：离屏解码零闪烁渲染、Mac 键鼠拖拽/悬停/快捷键/IME 跟随、移动端双指缩放平移与 60Hz 跟手滚动。

import { type RefObject, useCallback, useEffect, useRef, useState } from "react";
import { isComposing } from "../../components/keys";
import { reportError } from "../../state/errors";
import { copyAsyncText } from "../../state/ui";
import { extractCdpText, sendCdpInput } from "../../state/workspace";
import {
  clampStageZoom,
  mapStagePoint,
  SPECIAL_CDP_KEYS,
  type StageZoomState,
} from "./webViewport";
import styles from "./WebTab.module.css";

interface WebStageProps {
  stageRef: RefObject<HTMLDivElement | null>;
  attachedTabRef: RefObject<string | null>;
  frameSrc: string | null;
  frameSize: { width: number; height: number };
}

interface ActiveDrag {
  pointerId: number;
  button: "left" | "middle" | "right";
  mask: number;
  clickCount: number;
  lastSentX: number;
  lastSentY: number;
}

interface TouchGesture {
  mode: "tap-or-scroll" | "pan" | "pinch" | "pinch-settled";
  startX: number;
  startY: number;
  lastX: number;
  lastY: number;
  moved: boolean;
  pinchDist: number;
  pinchMidX: number;
  pinchMidY: number;
  baseZoom: StageZoomState;
}

const IDENTITY_ZOOM: StageZoomState = { scale: 1, tx: 0, ty: 0 };

function touchDistance(a: Touch, b: Touch): number {
  return Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY);
}

export function WebStage(props: WebStageProps) {
  const { stageRef, attachedTabRef, frameSrc, frameSize } = props;
  const hasFrame = Boolean(frameSrc);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const imeInputRef = useRef<HTMLInputElement | null>(null);
  const imeComposingRef = useRef(false);
  const latestImgRef = useRef<HTMLImageElement | null>(null);
  const decodeSeqRef = useRef(0);
  const zoomRef = useRef<StageZoomState>(IDENTITY_ZOOM);
  const frameSizeRef = useRef(frameSize);

  const activeDragRef = useRef<ActiveDrag | null>(null);
  const lastMoveAtRef = useRef(0);
  const lastClickRef = useRef<{
    time: number;
    x: number;
    y: number;
    button: string;
    count: number;
  } | null>(null);
  const lastTapAtRef = useRef(0);
  const [zoomPercent, setZoomPercent] = useState(100);

  const drawFrame = useCallback(() => {
    const canvas = canvasRef.current;
    const img = latestImgRef.current;
    if (!canvas || !img) return;
    const rect = canvas.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const dpr = Math.min(3, Math.max(1, window.devicePixelRatio || 2));
    const targetW = Math.max(1, Math.round(rect.width * dpr));
    const targetH = Math.max(1, Math.round(rect.height * dpr));
    if (canvas.width !== targetW || canvas.height !== targetH) {
      canvas.width = targetW;
      canvas.height = targetH;
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    const clamped = clampStageZoom(
      rect,
      zoomRef.current.scale,
      zoomRef.current.tx,
      zoomRef.current.ty,
    );
    zoomRef.current = clamped;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.clearRect(0, 0, targetW, targetH);
    ctx.imageSmoothingEnabled = true;
    ctx.imageSmoothingQuality = "high";
    ctx.setTransform(
      clamped.scale * dpr,
      0,
      0,
      clamped.scale * dpr,
      clamped.tx * dpr,
      clamped.ty * dpr,
    );
    ctx.drawImage(img, 0, 0, rect.width, rect.height);
  }, []);

  const resetZoom = useCallback(() => {
    zoomRef.current = IDENTITY_ZOOM;
    setZoomPercent(100);
    drawFrame();
  }, [drawFrame]);

  // 离屏异步解码最新画面帧后原子绘制到画布，切换/静止补帧零闪烁；切标签清零缩放状态。
  useEffect(() => {
    if (!frameSrc) {
      decodeSeqRef.current += 1;
      latestImgRef.current = null;
      zoomRef.current = IDENTITY_ZOOM;
      setZoomPercent(100);
      return;
    }
    const seq = (decodeSeqRef.current += 1);
    const img = new Image();
    img.decoding = "async";
    img.src = frameSrc;
    const commit = () => {
      const canvas = canvasRef.current;
      if (decodeSeqRef.current !== seq || !canvas) return;
      // 画面、逻辑尺寸与坐标映射同时切换，避免旧窄屏帧被新视口拉伸。
      latestImgRef.current = img;
      frameSizeRef.current = { width: frameSize.width, height: frameSize.height };
      canvas.style.setProperty("--frame-w", String(Math.max(1, frameSize.width)));
      canvas.style.setProperty("--frame-h", String(Math.max(1, frameSize.height)));
      drawFrame();
    };
    if (typeof img.decode === "function") {
      void img.decode().then(commit, () => {
        if (img.complete && img.naturalWidth > 0) commit();
      });
    } else {
      img.onload = commit;
    }
  }, [frameSrc, frameSize.width, frameSize.height, drawFrame]);

  // 面板拖拽调宽时即时重绘画布，防止静态画面拉伸或发虚。
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(() => drawFrame());
    ro.observe(canvas);
    return () => ro.disconnect();
  }, [hasFrame, drawFrame]);

  // 非被动 60Hz rAF 合并滚轮 + 移动端双指缩放/平移/单指滚页与点击手势（依赖 hasFrame 而非 frameSrc，绝不丢帧）。
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    let rafId = 0;
    let pendingDx = 0;
    let pendingDy = 0;
    let pendingX = 0;
    let pendingY = 0;
    let gesture: TouchGesture | null = null;

    const flushWheel = () => {
      rafId = 0;
      const id = attachedTabRef.current;
      const dx = Math.round(pendingDx);
      const dy = Math.round(pendingDy);
      pendingDx = 0;
      pendingDy = 0;
      if (!id || (dx === 0 && dy === 0)) return;
      void sendCdpInput(id, {
        kind: "wheel",
        x: pendingX,
        y: pendingY,
        delta_x: dx,
        delta_y: dy,
      }).catch(() => undefined);
    };

    const scheduleWheel = (x: number, y: number, dx: number, dy: number) => {
      pendingX = x;
      pendingY = y;
      pendingDx += dx;
      pendingDy += dy;
      if (!rafId) {
        rafId = window.requestAnimationFrame(flushWheel);
      }
    };

    const onWheel = (e: WheelEvent) => {
      if (!attachedTabRef.current) return;
      const pt = mapStagePoint(canvas, e.clientX, e.clientY, frameSizeRef.current, zoomRef.current);
      if (!pt) return;
      e.preventDefault();
      const unit = e.deltaMode === 1 ? 32 : e.deltaMode === 2 ? 400 : 1;
      scheduleWheel(pt.x, pt.y, e.deltaX * unit, e.deltaY * unit);
    };

    const beginPinch = (a: Touch, b: Touch) => {
      const rect = canvas.getBoundingClientRect();
      gesture = {
        mode: "pinch",
        startX: (a.clientX + b.clientX) / 2,
        startY: (a.clientY + b.clientY) / 2,
        lastX: (a.clientX + b.clientX) / 2,
        lastY: (a.clientY + b.clientY) / 2,
        moved: true,
        pinchDist: Math.max(10, touchDistance(a, b)),
        pinchMidX: (a.clientX + b.clientX) / 2 - rect.left,
        pinchMidY: (a.clientY + b.clientY) / 2 - rect.top,
        baseZoom: { ...zoomRef.current },
      };
    };

    const onTouchStart = (e: TouchEvent) => {
      if (e.touches.length >= 2) {
        const a = e.touches[0];
        const b = e.touches[1];
        if (a && b) beginPinch(a, b);
        return;
      }
      const t = e.touches[0];
      if (!t) return;
      gesture = {
        mode: zoomRef.current.scale > 1.02 ? "pan" : "tap-or-scroll",
        startX: t.clientX,
        startY: t.clientY,
        lastX: t.clientX,
        lastY: t.clientY,
        moved: false,
        pinchDist: 0,
        pinchMidX: 0,
        pinchMidY: 0,
        baseZoom: { ...zoomRef.current },
      };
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
        const curDist = Math.max(10, touchDistance(a, b));
        const midX = (a.clientX + b.clientX) / 2 - rect.left;
        const midY = (a.clientY + b.clientY) / 2 - rect.top;
        const nextScale = Math.max(
          1,
          Math.min(3.5, gesture.baseZoom.scale * (curDist / gesture.pinchDist)),
        );
        const ratio = nextScale / gesture.baseZoom.scale;
        const nextTx = midX - (gesture.pinchMidX - gesture.baseZoom.tx) * ratio;
        const nextTy = midY - (gesture.pinchMidY - gesture.baseZoom.ty) * ratio;
        const clamped = clampStageZoom(rect, nextScale, nextTx, nextTy);
        zoomRef.current = clamped;
        setZoomPercent(Math.round(clamped.scale * 100));
        drawFrame();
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
      if (
        !gesture.moved &&
        Math.hypot(t.clientX - gesture.startX, t.clientY - gesture.startY) <= 7
      ) {
        return;
      }
      gesture.moved = true;
      gesture.lastX = t.clientX;
      gesture.lastY = t.clientY;
      if (e.cancelable) e.preventDefault();

      if (gesture.mode === "pan") {
        const cur = zoomRef.current;
        zoomRef.current = clampStageZoom(rect, cur.scale, cur.tx + stepX, cur.ty + stepY);
        drawFrame();
        return;
      }
      const pt = mapStagePoint(canvas, t.clientX, t.clientY, frameSizeRef.current, zoomRef.current);
      if (pt) {
        scheduleWheel(pt.x, pt.y, -stepX * 1.6, -stepY * 1.6);
      }
    };

    const onTouchEnd = (e: TouchEvent) => {
      if (e.touches.length > 0) {
        if (gesture?.mode === "pinch") {
          gesture.mode = "pinch-settled";
        }
        return;
      }
      const g = gesture;
      gesture = null;
      if (rafId) {
        window.cancelAnimationFrame(rafId);
        flushWheel();
      }
      if (!g || g.moved || g.mode === "pinch" || g.mode === "pinch-settled") return;
      if (e.cancelable) e.preventDefault();
      const now = Date.now();
      if (zoomRef.current.scale > 1.02 && now - lastTapAtRef.current < 300) {
        lastTapAtRef.current = 0;
        zoomRef.current = IDENTITY_ZOOM;
        setZoomPercent(100);
        drawFrame();
        return;
      }
      lastTapAtRef.current = now;
      const id = attachedTabRef.current;
      if (!id) return;
      const pt = mapStagePoint(canvas, g.startX, g.startY, frameSizeRef.current, zoomRef.current);
      if (!pt) return;
      void sendCdpInput(id, { kind: "click", x: pt.x, y: pt.y, button: "left" }).catch(reportError);
    };

    const onTouchCancel = () => {
      gesture = null;
      if (rafId) {
        window.cancelAnimationFrame(rafId);
        flushWheel();
      }
    };

    canvas.addEventListener("wheel", onWheel, { passive: false });
    canvas.addEventListener("touchstart", onTouchStart, { passive: true });
    canvas.addEventListener("touchmove", onTouchMove, { passive: false });
    canvas.addEventListener("touchend", onTouchEnd, { passive: false });
    canvas.addEventListener("touchcancel", onTouchCancel, { passive: true });
    return () => {
      if (rafId) window.cancelAnimationFrame(rafId);
      canvas.removeEventListener("wheel", onWheel);
      canvas.removeEventListener("touchstart", onTouchStart);
      canvas.removeEventListener("touchmove", onTouchMove);
      canvas.removeEventListener("touchend", onTouchEnd);
      canvas.removeEventListener("touchcancel", onTouchCancel);
    };
  }, [attachedTabRef, hasFrame, drawFrame]);

  const focusImeAt = (clientX: number, clientY: number) => {
    const ime = imeInputRef.current;
    if (!ime) return;
    const maxX = Math.max(8, window.innerWidth - 24);
    const maxY = Math.max(8, window.innerHeight - 24);
    ime.style.setProperty("--ime-x", `${Math.max(8, Math.min(maxX, Math.round(clientX)))}px`);
    ime.style.setProperty("--ime-y", `${Math.max(8, Math.min(maxY, Math.round(clientY)))}px`);
    ime.focus({ preventScroll: true });
  };

  const handlePointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch") return;
    const id = attachedTabRef.current;
    if (!id) return;
    const pt = mapStagePoint(
      e.currentTarget,
      e.clientX,
      e.clientY,
      frameSizeRef.current,
      zoomRef.current,
    );
    if (!pt) return;
    e.preventDefault();
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {
      // 某些合成指针事件不支持 capture
    }
    focusImeAt(e.clientX, e.clientY);

    const button: "left" | "middle" | "right" =
      e.button === 2 ? "right" : e.button === 1 ? "middle" : "left";
    const mask = button === "right" ? 2 : button === "middle" ? 4 : 1;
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
      pointerId: e.pointerId,
      button,
      mask,
      clickCount,
      lastSentX: pt.x,
      lastSentY: pt.y,
    };
    lastMoveAtRef.current = now;
    void sendCdpInput(id, {
      kind: "mouse_down",
      x: pt.x,
      y: pt.y,
      button,
      click_count: clickCount,
    }).catch(reportError);
  };

  const handlePointerMove = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch") return;
    const id = attachedTabRef.current;
    if (!id) return;
    const drag = activeDragRef.current;
    const now = Date.now();
    const minInterval = drag ? 24 : 50;
    if (now - lastMoveAtRef.current < minInterval) return;
    const pt = mapStagePoint(
      e.currentTarget,
      e.clientX,
      e.clientY,
      frameSizeRef.current,
      zoomRef.current,
    );
    if (!pt) return;
    lastMoveAtRef.current = now;
    if (drag) {
      drag.lastSentX = pt.x;
      drag.lastSentY = pt.y;
    }
    const buttons = drag ? e.buttons || drag.mask : 0;
    void sendCdpInput(id, { kind: "mouse_move", x: pt.x, y: pt.y, buttons }).catch(() => undefined);
  };

  const finishPointerDrag = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch") return;
    const drag = activeDragRef.current;
    if (!drag || drag.pointerId !== e.pointerId) return;
    activeDragRef.current = null;
    try {
      if (e.currentTarget.hasPointerCapture(e.pointerId)) {
        e.currentTarget.releasePointerCapture(e.pointerId);
      }
    } catch {
      // 忽略已自动释放的捕获
    }
    const id = attachedTabRef.current;
    if (!id) return;
    const pt = mapStagePoint(
      e.currentTarget,
      e.clientX,
      e.clientY,
      frameSizeRef.current,
      zoomRef.current,
    );
    if (!pt) return;
    if (pt.x !== drag.lastSentX || pt.y !== drag.lastSentY) {
      void sendCdpInput(id, {
        kind: "mouse_move",
        x: pt.x,
        y: pt.y,
        buttons: drag.mask,
      }).catch(() => undefined);
    }
    void sendCdpInput(id, {
      kind: "mouse_up",
      x: pt.x,
      y: pt.y,
      button: drag.button,
      click_count: drag.clickCount,
    }).catch(reportError);
  };

  const handleImeKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    const id = attachedTabRef.current;
    if (!id || imeComposingRef.current || isComposing(e)) return;
    if (e.metaKey || e.ctrlKey) {
      const lower = e.key.toLowerCase();
      const modifiers =
        (e.altKey ? 1 : 0) | (e.ctrlKey ? 2 : 0) | (e.metaKey ? 4 : 0) | (e.shiftKey ? 8 : 0);
      if (lower === "v" && !e.altKey && !e.shiftKey) {
        // 放行原生 paste 事件，由 handleImePaste 直接读取系统剪贴板并插入远程页面。
        return;
      }
      if (lower === "c" && !e.altKey && !e.shiftKey) {
        e.preventDefault();
        copyAsyncText(
          extractCdpText(id, true).catch((err) => {
            reportError(err);
            return "";
          }),
          "已复制选中内容",
        );
        return;
      }
      if (lower === "x" && !e.altKey && !e.shiftKey) {
        e.preventDefault();
        const extracted = extractCdpText(id, true).catch((err) => {
          reportError(err);
          return "";
        });
        copyAsyncText(extracted, "已剪切选中内容");
        void extracted.then(() =>
          sendCdpInput(id, { kind: "shortcut", key: "x", modifiers }).catch(reportError),
        );
        return;
      }
      if (lower === "a" || lower === "z" || lower === "y") {
        e.preventDefault();
        void sendCdpInput(id, { kind: "shortcut", key: lower, modifiers }).catch(reportError);
      }
      return;
    }
    if (SPECIAL_CDP_KEYS.has(e.key)) {
      e.preventDefault();
      void sendCdpInput(id, { kind: "key", key: e.key }).catch(reportError);
    }
  };

  const handleImeChange = (e: React.ChangeEvent<HTMLInputElement>) => {
    if (imeComposingRef.current) return;
    const text = e.target.value;
    e.target.value = "";
    const id = attachedTabRef.current;
    if (id && text) {
      void sendCdpInput(id, { kind: "text", text }).catch(reportError);
    }
  };

  const handleImeCompositionEnd = (e: React.CompositionEvent<HTMLInputElement>) => {
    imeComposingRef.current = false;
    const text = e.currentTarget.value;
    e.currentTarget.value = "";
    const id = attachedTabRef.current;
    if (id && text) {
      void sendCdpInput(id, { kind: "text", text }).catch(reportError);
    }
  };

  const handleImePaste = (e: React.ClipboardEvent<HTMLInputElement>) => {
    const id = attachedTabRef.current;
    const text = e.clipboardData.getData("text");
    if (!id || !text) return;
    e.preventDefault();
    void sendCdpInput(id, { kind: "text", text }).catch(reportError);
  };

  return (
    <div className={styles.stageBox}>
      <div className={styles.stageWrap} ref={stageRef}>
        <input
          ref={imeInputRef}
          type="text"
          aria-hidden="true"
          tabIndex={-1}
          className={styles.imeProxy}
          onKeyDown={handleImeKeyDown}
          onChange={handleImeChange}
          onCompositionStart={() => {
            imeComposingRef.current = true;
          }}
          onCompositionEnd={handleImeCompositionEnd}
          onPaste={handleImePaste}
        />
        {hasFrame ? (
          <canvas
            ref={canvasRef}
            aria-label="浏览器实况"
            tabIndex={0}
            className={styles.cdpCanvas}
            onPointerDown={handlePointerDown}
            onPointerMove={handlePointerMove}
            onPointerUp={finishPointerDrag}
            onPointerCancel={finishPointerDrag}
            onContextMenu={(e) => e.preventDefault()}
          />
        ) : (
          <div className={styles.empty}>等待画面…</div>
        )}
      </div>
      {zoomPercent > 100 ? (
        <button
          type="button"
          className={styles.zoomBadge}
          onClick={resetZoom}
          title="恢复 100% 缩放"
        >
          {zoomPercent}% · 重置
        </button>
      ) : null}
    </div>
  );
}
