// 网页实况视网膜画布：离屏解码零闪烁渲染、Mac 键鼠拖拽/悬停/快捷键/IME 跟随、移动端双指缩放平移与 60Hz 跟手滚动。

import { type RefObject, useCallback, useEffect, useRef, useState } from "react";
import { isComposing } from "../../components/keys";
import { reportError } from "../../state/errors";
import { copyAsyncText } from "../../state/ui";
import { extractCdpSelection, sendCdpInput } from "../../state/workspace";
import type { WebCdpInputEvent } from "../../protocol";
import { bindStageGestures } from "./webStageGestures";
import {
  clearStageCanvas,
  createContinuousInputQueue,
  IDENTITY_ZOOM,
  keyModifierMask,
  mapStagePoint,
  paintStageCanvas,
  pointerButtonSpec,
  SPECIAL_CDP_KEYS,
  type StageFrame,
  type StageFrameSink,
  type StageZoomState,
} from "./webViewport";
import styles from "./WebTab.module.css";

interface WebStageProps {
  stageRef: RefObject<HTMLDivElement | null>;
  attachedTabRef: RefObject<string | null>;
  frameSrc?: string | null;
  frameSize?: { width: number; height: number };
  hasFrame?: boolean;
  frameSinkRef?: RefObject<StageFrameSink | null>;
  scopeKey?: string;
  emptyText?: string;
}

interface ActiveDrag {
  tabId: string;
  pointerId: number;
  button: "left" | "middle" | "right";
  mask: number;
  clickCount: number;
  lastSentX: number;
  lastSentY: number;
}

const DEFAULT_FRAME_SIZE = { width: 1280, height: 800 };

export function WebStage(props: WebStageProps) {
  const {
    stageRef,
    attachedTabRef,
    frameSrc = null,
    frameSize = DEFAULT_FRAME_SIZE,
    hasFrame: hasFrameProp,
    frameSinkRef,
    scopeKey = "",
    emptyText,
  } = props;
  const hasFrame = hasFrameProp ?? Boolean(frameSrc);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const imeInputRef = useRef<HTMLInputElement | null>(null);
  const imeComposingRef = useRef(false);
  const latestImgRef = useRef<HTMLImageElement | null>(null);
  const scopeSeqRef = useRef(0);
  const decodingRef = useRef(false);
  const pendingFrameRef = useRef<StageFrame | null>(null);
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
    zoomRef.current = paintStageCanvas(canvas, img, zoomRef.current);
  }, []);

  const resetZoom = useCallback(() => {
    zoomRef.current = IDENTITY_ZOOM;
    setZoomPercent(100);
    drawFrame();
  }, [drawFrame]);

  const sendInput = useCallback(
    (tabId: string, input: WebCdpInputEvent, report = true) => {
      if (attachedTabRef.current !== tabId) return;
      void sendCdpInput(tabId, input).catch((err) => {
        if (report && attachedTabRef.current === tabId) reportError(err);
      });
    },
    [attachedTabRef],
  );

  const inputQueueRef = useRef<ReturnType<typeof createContinuousInputQueue> | null>(null);
  if (!inputQueueRef.current) {
    inputQueueRef.current = createContinuousInputQueue((tabId, input) => {
      if (attachedTabRef.current !== tabId) return Promise.resolve();
      return sendCdpInput(tabId, input).catch(() => undefined);
    });
  }

  const resetInteractionState = useCallback(() => {
    scopeSeqRef.current += 1;
    decodingRef.current = false;
    pendingFrameRef.current = null;
    latestImgRef.current = null;
    activeDragRef.current = null;
    inputQueueRef.current?.clear();
    lastClickRef.current = null;
    lastTapAtRef.current = 0;
    zoomRef.current = IDENTITY_ZOOM;
    setZoomPercent(100);
    imeComposingRef.current = false;
    const ime = imeInputRef.current;
    if (ime) {
      ime.value = "";
      ime.blur();
    }
    clearStageCanvas(canvasRef.current);
  }, []);

  // 切换会话、Hub、目标页面或断线时立即清理旧画面、拖拽、缩放与输入法状态。
  useEffect(() => {
    resetInteractionState();
    return () => {
      scopeSeqRef.current += 1;
      decodingRef.current = false;
      pendingFrameRef.current = null;
      latestImgRef.current = null;
      activeDragRef.current = null;
    };
  }, [scopeKey, resetInteractionState]);

  // 单槽背压合并解码：同一时刻最多 1 个在途 decode，新到帧覆写待解码槽，解码完成立即上屏再继续消费最新帧。
  const pumpDecode = useCallback(() => {
    if (decodingRef.current) return;
    const next = pendingFrameRef.current;
    if (!next) return;
    pendingFrameRef.current = null;
    decodingRef.current = true;
    const myScope = scopeSeqRef.current;
    const img = new Image();
    img.decoding = "async";
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      if (scopeSeqRef.current !== myScope) return;
      decodingRef.current = false;
      if (ok) {
        latestImgRef.current = img;
        frameSizeRef.current = { width: next.width, height: next.height };
        const canvas = canvasRef.current;
        if (canvas) {
          canvas.style.setProperty("--frame-w", String(Math.max(1, next.width)));
          canvas.style.setProperty("--frame-h", String(Math.max(1, next.height)));
          drawFrame();
        }
      }
      if (pendingFrameRef.current) pumpDecode();
    };
    if (typeof img.decode === "function") {
      img.src = next.src;
      void img.decode().then(
        () => finish(true),
        () => finish(img.complete && img.naturalWidth > 0),
      );
    } else {
      img.onload = () => finish(true);
      img.onerror = () => finish(false);
      img.src = next.src;
    }
  }, [drawFrame]);

  useEffect(() => {
    if (!frameSinkRef) return;
    frameSinkRef.current = (frame) => {
      if (!frame) {
        resetInteractionState();
        return;
      }
      pendingFrameRef.current = frame;
      pumpDecode();
    };
    return () => {
      frameSinkRef.current = null;
    };
  }, [frameSinkRef, pumpDecode, resetInteractionState]);

  useEffect(() => {
    if (frameSinkRef && !frameSrc) return;
    if (!frameSrc) {
      resetInteractionState();
      return;
    }
    pendingFrameRef.current = { src: frameSrc, width: frameSize.width, height: frameSize.height };
    pumpDecode();
  }, [
    frameSinkRef,
    scopeKey,
    frameSrc,
    frameSize.width,
    frameSize.height,
    pumpDecode,
    resetInteractionState,
  ]);

  // 画布首次挂载或面板拖拽调宽时即时重绘最新解码帧，避免首帧竞态与拉伸发虚。
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    if (latestImgRef.current) {
      canvas.style.setProperty("--frame-w", String(Math.max(1, frameSizeRef.current.width)));
      canvas.style.setProperty("--frame-h", String(Math.max(1, frameSizeRef.current.height)));
      drawFrame();
    }
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(() => drawFrame());
    ro.observe(canvas);
    return () => ro.disconnect();
  }, [scopeKey, hasFrame, drawFrame]);

  // 非被动 60Hz rAF 合并滚轮 + 移动端双指缩放/平移/单指滚页与点击手势（依赖 hasFrame 而非帧内容，绝不丢帧）。
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    return bindStageGestures({
      canvas,
      attachedTabRef,
      frameSizeRef,
      zoomRef,
      lastTapAtRef,
      setZoomPercent,
      drawFrame,
      pushWheel: (tabId, x, y, dx, dy) => inputQueueRef.current?.pushWheel(tabId, x, y, dx, dy),
      sendInput,
    });
  }, [scopeKey, attachedTabRef, hasFrame, drawFrame, sendInput]);

  const focusImeAt = (clientX: number, clientY: number) => {
    const ime = imeInputRef.current;
    if (!ime) return;
    const maxX = Math.max(8, window.innerWidth - 24);
    const maxY = Math.max(8, window.innerHeight - 24);
    ime.style.setProperty("--ime-x", `${Math.max(8, Math.min(maxX, Math.round(clientX)))}px`);
    ime.style.setProperty("--ime-y", `${Math.max(8, Math.min(maxY, Math.round(clientY)))}px`);
    ime.focus({ preventScroll: true });
  };

  const pointAt = (el: HTMLElement, x: number, y: number) =>
    mapStagePoint(el, x, y, frameSizeRef.current, zoomRef.current);

  const handlePointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch") return;
    const id = attachedTabRef.current;
    if (!id) return;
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
      button,
      mask,
      clickCount,
      lastSentX: pt.x,
      lastSentY: pt.y,
    };
    lastMoveAtRef.current = now;
    sendInput(id, { kind: "mouse_down", x: pt.x, y: pt.y, button, click_count: clickCount });
  };

  const handlePointerMove = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch") return;
    const id = attachedTabRef.current;
    if (!id) return;
    const drag = activeDragRef.current;
    if (drag && drag.tabId !== id) {
      activeDragRef.current = null;
      return;
    }
    const now = Date.now();
    const minInterval = drag ? 24 : 50;
    if (now - lastMoveAtRef.current < minInterval) return;
    const pt = pointAt(e.currentTarget, e.clientX, e.clientY);
    if (!pt) return;
    lastMoveAtRef.current = now;
    if (drag) {
      drag.lastSentX = pt.x;
      drag.lastSentY = pt.y;
    }
    const buttons = drag ? e.buttons || drag.mask : 0;
    inputQueueRef.current?.pushMove(id, pt.x, pt.y, buttons);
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
    if (!id || drag.tabId !== id) return;
    const pt = pointAt(e.currentTarget, e.clientX, e.clientY);
    if (!pt) return;
    if (pt.x !== drag.lastSentX || pt.y !== drag.lastSentY) {
      sendInput(id, { kind: "mouse_move", x: pt.x, y: pt.y, buttons: drag.mask }, false);
    }
    sendInput(id, {
      kind: "mouse_up",
      x: pt.x,
      y: pt.y,
      button: drag.button,
      click_count: drag.clickCount,
    });
  };

  const handleImeKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    const id = attachedTabRef.current;
    if (!id || imeComposingRef.current || isComposing(e)) return;
    if (e.metaKey || e.ctrlKey) {
      const lower = e.key.toLowerCase();
      const modifiers = keyModifierMask(e);
      if (lower === "v" && !e.altKey && !e.shiftKey) {
        // 放行原生 paste 事件，由 handleImePaste 直接读取系统剪贴板并插入远程页面。
        return;
      }
      if (lower === "c" && !e.altKey && !e.shiftKey) {
        e.preventDefault();
        copyAsyncText(
          extractCdpSelection(id)
            .then((text) => (attachedTabRef.current === id ? text : ""))
            .catch((err) => {
              if (attachedTabRef.current === id) reportError(err);
              return "";
            }),
          "已复制选中内容",
        );
        return;
      }
      if (lower === "x" && !e.altKey && !e.shiftKey) {
        e.preventDefault();
        const extracted = extractCdpSelection(id)
          .then((text) => (attachedTabRef.current === id ? text : ""))
          .catch((err) => {
            if (attachedTabRef.current === id) reportError(err);
            return "";
          });
        copyAsyncText(extracted, "已剪切选中内容");
        void extracted.then(() => {
          if (attachedTabRef.current === id) {
            sendInput(id, { kind: "shortcut", key: "x", modifiers });
          }
        });
        return;
      }
      if (lower === "a" || lower === "z" || lower === "y") {
        e.preventDefault();
        sendInput(id, { kind: "shortcut", key: lower, modifiers });
      }
      return;
    }
    if (SPECIAL_CDP_KEYS.has(e.key)) {
      e.preventDefault();
      sendInput(id, { kind: "key", key: e.key });
    }
  };

  const handleImeChange = (e: React.ChangeEvent<HTMLInputElement>) => {
    if (imeComposingRef.current) return;
    const text = e.target.value;
    e.target.value = "";
    const id = attachedTabRef.current;
    if (id && text) sendInput(id, { kind: "text", text });
  };

  const handleImeCompositionEnd = (e: React.CompositionEvent<HTMLInputElement>) => {
    imeComposingRef.current = false;
    const text = e.currentTarget.value;
    e.currentTarget.value = "";
    const id = attachedTabRef.current;
    if (id && text) sendInput(id, { kind: "text", text });
  };

  const handleImePaste = (e: React.ClipboardEvent<HTMLInputElement>) => {
    const id = attachedTabRef.current;
    const text = e.clipboardData.getData("text");
    if (!id || !text) return;
    e.preventDefault();
    sendInput(id, { kind: "text", text });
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
          <div className={styles.empty}>{emptyText ?? "等待画面…"}</div>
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
