// 网页实况视网膜画布：离屏解码零闪烁渲染、Mac 键鼠拖拽/悬停/快捷键/IME 跟随、移动端双指缩放平移与 60Hz 跟手滚动。

import {
  type RefObject,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";
import { isComposing } from "../../components/keys";
import { reportError } from "../../state/errors";
import { copyAsyncText } from "../../state/ui";
import { ackCdpFrame, extractCdpSelection, sendCdpInput } from "../../state/workspace";
import type { WebCdpInputEvent } from "../../protocol";
import {
  type AiCursorPulse,
  type DecodedStageImage,
  decodeStageFrame,
  disposeStageImage,
  paintAiCursorPulse,
} from "./webFrameDecoder";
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
  frameSinkRef: RefObject<StageFrameSink | null>;
  agentPointerSinkRef?: RefObject<((pulse: AiCursorPulse) => void) | null>;
  onFirstPaint?: () => void;
  onFrameDecoded?: () => void;
  scopeKey?: string;
  emptyText?: string;
}

interface ActiveDrag {
  tabId: string;
  pointerId: number;
  button: "left" | "middle" | "right";
  mask: number;
  clickCount: number;
  lastPoint: { x: number; y: number };
}

const DEFAULT_FRAME_SIZE = { width: 1280, height: 800 };

export function WebStage(props: WebStageProps) {
  const {
    stageRef,
    attachedTabRef,
    frameSinkRef,
    agentPointerSinkRef,
    onFirstPaint,
    onFrameDecoded,
    scopeKey = "",
    emptyText,
  } = props;
  const [phase, setPhase] = useState<"empty" | "decoded" | "ready">("empty");
  const hasImage = phase !== "empty";
  const hasFrame = phase === "ready";
  const paintedRef = useRef(false);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const imeInputRef = useRef<HTMLInputElement | null>(null);
  const imeComposingRef = useRef(false);
  const lastImePosRef = useRef<{ x: number; y: number } | null>(null);
  const latestImgRef = useRef<DecodedStageImage | null>(null);
  const cursorPulseRef = useRef<AiCursorPulse | null>(null);
  const cursorRafRef = useRef<number | null>(null);
  const scopeSeqRef = useRef(0);
  const decodingRef = useRef(false);
  const pendingFrameRef = useRef<StageFrame | null>(null);
  const zoomRef = useRef<StageZoomState>(IDENTITY_ZOOM);
  const frameSizeRef = useRef(DEFAULT_FRAME_SIZE);
  const appliedFrameVarsRef = useRef({ w: 0, h: 0 });
  const canvasSizeRef = useRef<{ width: number; height: number } | null>(null);
  const resizeRafRef = useRef<number | null>(null);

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

  const drawFrame = useCallback(
    (interactive = false) => {
      const canvas = canvasRef.current;
      const frame = latestImgRef.current;
      if (!canvas || !frame) return;
      const w = Math.max(1, frame.width);
      const h = Math.max(1, frame.height);
      // 仅在帧尺寸真实变化时写入 CSS 变量，避免每帧无谓样式脏标记触发强制回流。
      const prevDims = appliedFrameVarsRef.current;
      if (prevDims.w !== w || prevDims.h !== h) {
        prevDims.w = w;
        prevDims.h = h;
        canvasSizeRef.current = null;
        canvas.style.setProperty("--frame-w", String(w));
        canvas.style.setProperty("--frame-h", String(h));
      }
      const zoom = paintStageCanvas(canvas, frame.source, zoomRef.current, {
        interactive,
        cachedSize: canvasSizeRef.current,
      });
      if (!zoom) return;
      frameSizeRef.current = { width: frame.width, height: frame.height };
      zoomRef.current = zoom;
      if (cursorPulseRef.current) {
        const rect = canvasSizeRef.current ?? canvas.getBoundingClientRect();
        const active = paintAiCursorPulse(
          canvas,
          cursorPulseRef.current,
          rect,
          frameSizeRef.current,
          performance.now(),
        );
        if (!active) cursorPulseRef.current = null;
      }
      if (!paintedRef.current) {
        paintedRef.current = true;
        setPhase("ready");
        onFirstPaint?.();
      }
    },
    [onFirstPaint],
  );

  const resetZoom = useCallback(() => {
    zoomRef.current = IDENTITY_ZOOM;
    appliedFrameVarsRef.current = { w: 0, h: 0 };
    canvasSizeRef.current = null;
    if (resizeRafRef.current !== null) {
      window.cancelAnimationFrame(resizeRafRef.current);
      resizeRafRef.current = null;
    }
    setZoomPercent(100);
    drawFrame();
  }, [drawFrame]);

  const sendInput = useCallback(
    (
      tabId: string,
      input: WebCdpInputEvent,
      report = input.kind !== "mouse_move" && input.kind !== "wheel",
    ) => {
      if (attachedTabRef.current !== tabId) return Promise.resolve();
      return sendCdpInput(tabId, input).catch((err) => {
        if (report && attachedTabRef.current === tabId) reportError(err);
      });
    },
    [attachedTabRef],
  );

  const inputQueue = useMemo(() => createContinuousInputQueue(sendInput), [sendInput]);

  const resetInteractionState = useCallback(() => {
    scopeSeqRef.current += 1;
    paintedRef.current = false;
    setPhase("empty");
    decodingRef.current = false;
    pendingFrameRef.current = null;
    disposeStageImage(latestImgRef.current);
    latestImgRef.current = null;
    cursorPulseRef.current = null;
    if (cursorRafRef.current !== null) {
      window.cancelAnimationFrame(cursorRafRef.current);
      cursorRafRef.current = null;
    }
    activeDragRef.current = null;
    inputQueue.clear();
    lastClickRef.current = null;
    lastMoveAtRef.current = 0;
    lastTapAtRef.current = 0;
    zoomRef.current = IDENTITY_ZOOM;
    appliedFrameVarsRef.current = { w: 0, h: 0 };
    canvasSizeRef.current = null;
    if (resizeRafRef.current !== null) {
      window.cancelAnimationFrame(resizeRafRef.current);
      resizeRafRef.current = null;
    }
    setZoomPercent(100);
    imeComposingRef.current = false;
    lastImePosRef.current = null;
    const ime = imeInputRef.current;
    if (ime) {
      ime.value = "";
      if (document.activeElement === ime) ime.blur();
    }
    clearStageCanvas(canvasRef.current);
  }, [inputQueue]);

  // 切换会话、Hub、目标页面或断线时立即清理旧画面、拖拽、缩放与输入法状态。
  useLayoutEffect(() => {
    resetInteractionState();
    return () => {
      scopeSeqRef.current += 1;
      decodingRef.current = false;
      pendingFrameRef.current = null;
      disposeStageImage(latestImgRef.current);
      latestImgRef.current = null;
      cursorPulseRef.current = null;
      if (cursorRafRef.current !== null) {
        window.cancelAnimationFrame(cursorRafRef.current);
        cursorRafRef.current = null;
      }
      activeDragRef.current = null;
      inputQueue.clear();
    };
  }, [scopeKey, resetInteractionState, inputQueue]);

  // 单槽背压离屏解码（createImageBitmap 优先 + 及时 close 释放位图内存；不支持时平滑回落 Image）。
  const pumpDecode = useCallback(() => {
    if (decodingRef.current) return;
    const next = pendingFrameRef.current;
    if (!next) return;
    pendingFrameRef.current = null;
    decodingRef.current = true;
    const myScope = scopeSeqRef.current;
    void decodeStageFrame(next).then((decoded) => {
      if (scopeSeqRef.current !== myScope) {
        disposeStageImage(decoded);
        return;
      }
      decodingRef.current = false;
      if (decoded) {
        disposeStageImage(latestImgRef.current);
        latestImgRef.current = decoded;
        onFrameDecoded?.();
        const tabId = attachedTabRef.current;
        if (tabId && next.frameId !== undefined) {
          void ackCdpFrame(tabId, next.frameId).catch(() => undefined);
        }
        if (canvasRef.current) drawFrame();
        else setPhase("decoded");
      }
      if (pendingFrameRef.current) pumpDecode();
    });
  }, [attachedTabRef, drawFrame, onFrameDecoded]);

  useEffect(() => {
    if (!agentPointerSinkRef) return;
    const tick = () => {
      cursorRafRef.current = null;
      drawFrame();
      if (cursorPulseRef.current) {
        cursorRafRef.current = window.requestAnimationFrame(tick);
      }
    };
    agentPointerSinkRef.current = (pulse) => {
      cursorPulseRef.current = pulse;
      if (cursorRafRef.current === null && canvasRef.current) {
        cursorRafRef.current = window.requestAnimationFrame(tick);
      }
    };
    return () => {
      agentPointerSinkRef.current = null;
      if (cursorRafRef.current !== null) {
        window.cancelAnimationFrame(cursorRafRef.current);
        cursorRafRef.current = null;
      }
    };
  }, [agentPointerSinkRef, drawFrame]);

  useEffect(() => {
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

  // 画布首次挂载或面板拖拽调宽时 rAF 合并重绘最新解码帧，避免首帧竞态与连帧回流。
  useLayoutEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    drawFrame();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver((entries) => {
      const box = entries[0]?.contentRect;
      if (box && box.width > 0 && box.height > 0) {
        canvasSizeRef.current = { width: box.width, height: box.height };
      } else {
        canvasSizeRef.current = null;
      }
      if (resizeRafRef.current !== null) return;
      resizeRafRef.current = window.requestAnimationFrame(() => {
        resizeRafRef.current = null;
        drawFrame(true);
      });
    });
    ro.observe(canvas);
    return () => {
      ro.disconnect();
      if (resizeRafRef.current !== null) {
        window.cancelAnimationFrame(resizeRafRef.current);
        resizeRafRef.current = null;
      }
    };
  }, [scopeKey, hasImage, drawFrame]);

  // 非被动 60Hz rAF 合并滚轮 + 移动端双指缩放/平移/单指滚页与点击手势（依赖 hasFrame 而非帧内容，绝不丢帧）。
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas || !hasFrame) return;
    return bindStageGestures({
      canvas,
      attachedTabRef,
      frameSizeRef,
      zoomRef,
      lastTapAtRef,
      setZoomPercent,
      drawFrame,
      pushWheel: inputQueue.pushWheel,
      sendInput,
    });
  }, [scopeKey, attachedTabRef, hasFrame, drawFrame, sendInput, inputQueue]);

  const focusImeAt = (clientX: number, clientY: number) => {
    const ime = imeInputRef.current;
    if (!ime) return;
    const maxX = Math.max(8, window.innerWidth - 24);
    const maxY = Math.max(8, window.innerHeight - 24);
    const nextX = Math.max(8, Math.min(maxX, Math.round(clientX)));
    const nextY = Math.max(8, Math.min(maxY, Math.round(clientY)));
    const prev = lastImePosRef.current;
    if (!prev || Math.hypot(nextX - prev.x, nextY - prev.y) > 8) {
      lastImePosRef.current = { x: nextX, y: nextY };
      ime.style.setProperty("--ime-x", `${nextX}px`);
      ime.style.setProperty("--ime-y", `${nextY}px`);
    }
    // 已聚焦时不再反复 focus，避免 macOS 每次点击画布触发输入法 ViewBridge 重连风暴。
    if (document.activeElement !== ime) {
      ime.focus({ preventScroll: true });
    }
  };

  const pointAt = (el: HTMLElement, x: number, y: number) =>
    mapStagePoint(el, x, y, frameSizeRef.current, zoomRef.current);

  const handlePointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch" || !hasFrame) return;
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
      lastPoint: pt,
    };
    lastMoveAtRef.current = now;
    inputQueue.enqueueBoundary(id, {
      kind: "mouse_down",
      x: pt.x,
      y: pt.y,
      button,
      click_count: clickCount,
    });
  };

  const handlePointerMove = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch" || !hasFrame) return;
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
    if (drag) drag.lastPoint = pt;
    const buttons = drag ? e.buttons || drag.mask : 0;
    inputQueue.pushMove(id, pt.x, pt.y, buttons);
  };

  // 窗口失焦时清理未完成的拖拽态，避免切回后悬停移动仍携带旧按键掩码。
  useEffect(() => {
    const clearDrag = () => {
      activeDragRef.current = null;
    };
    window.addEventListener("blur", clearDrag);
    return () => window.removeEventListener("blur", clearDrag);
  }, []);

  const finishPointerDrag = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (e.pointerType === "touch" || !hasFrame) return;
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
    const pt = pointAt(e.currentTarget, e.clientX, e.clientY) ?? drag.lastPoint;
    inputQueue.enqueueBoundary(id, {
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
      if ((lower === "c" || lower === "x") && !e.altKey && !e.shiftKey) {
        e.preventDefault();
        const extracted = extractCdpSelection(id)
          .then((text) => (attachedTabRef.current === id ? text : ""))
          .catch((err) => {
            if (attachedTabRef.current === id) reportError(err);
            return "";
          });
        void copyAsyncText(extracted, "已复制选中内容").then((copied) => {
          if (lower === "x" && copied === true && attachedTabRef.current === id) {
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
    if (!id || !text) return;
    // 单个可打印 ASCII 走真实键盘事件（让密码框/验证码/风控脚本收到完整 keydown+keyup），同时完全不干扰中文输入法起词。
    if (text.length === 1 && text >= " " && text <= "~") {
      sendInput(id, { kind: "key", key: text });
      return;
    }
    sendInput(id, { kind: "text", text });
  };

  const handleImeCompositionEnd = (e: React.CompositionEvent<HTMLInputElement>) => {
    imeComposingRef.current = false;
    lastImePosRef.current = null;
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
        {createPortal(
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
          />,
          document.body,
        )}
        {hasImage ? (
          <canvas
            ref={canvasRef}
            aria-label={hasFrame ? "浏览器实况" : undefined}
            tabIndex={0}
            className={styles.cdpCanvas}
            onPointerDown={handlePointerDown}
            onPointerMove={handlePointerMove}
            onPointerUp={finishPointerDrag}
            onPointerCancel={finishPointerDrag}
            onLostPointerCapture={finishPointerDrag}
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
