// 网页实况视网膜画布：离屏解码零闪烁渲染、键鼠拖拽/悬停/快捷键/IME 跟随、移动端双指缩放平移与 60Hz 跟手滚动。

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
import { observeElementResize } from "../../components/asyncHooks";
import type { WebCdpInputEvent } from "../../protocol";
import { capabilities } from "../../state/connection";
import { reportError } from "../../state/errors";
import { ackCdpFrame, sendCdpInput } from "../../state/workspace";
import { useStageIme } from "./useStageIme";
import { useStagePointer } from "./useStagePointer";
import {
  AI_CURSOR_DURATION_MS,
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
  paintStageCanvas,
  type StageFrame,
  type StageFrameSink,
  type StageZoomState,
} from "./webViewport";
import styles from "./WebTab.module.css";
import chrome from "./workspaceChrome.module.css";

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

const DEFAULT_FRAME_SIZE = { width: 1280, height: 800 };
const RESIZE_SHARPEN_DELAY_MS = 150;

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
  const hasHardwareKeyboard = capabilities().hasHardwareKeyboard;
  const [phase, setPhase] = useState<"empty" | "decoded" | "ready">("empty");
  const hasImage = phase !== "empty";
  const hasFrame = phase === "ready";
  const paintedRef = useRef(false);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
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
  const resizeSettleTimerRef = useRef<number | null>(null);
  const lastTapAtRef = useRef(0);
  const [zoomPercent, setZoomPercent] = useState(100);

  const drawFrame = useCallback(
    (interactive = false) => {
      const pulse = cursorPulseRef.current;
      if (pulse) {
        const elapsed = performance.now() - pulse.startedAt;
        if (elapsed < 0 || elapsed >= AI_CURSOR_DURATION_MS) cursorPulseRef.current = null;
      }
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

  const cancelResizePending = useCallback(() => {
    if (resizeRafRef.current !== null) {
      window.cancelAnimationFrame(resizeRafRef.current);
      resizeRafRef.current = null;
    }
    if (resizeSettleTimerRef.current !== null) {
      window.clearTimeout(resizeSettleTimerRef.current);
      resizeSettleTimerRef.current = null;
    }
  }, []);

  const resetZoomRefs = useCallback(() => {
    zoomRef.current = IDENTITY_ZOOM;
    appliedFrameVarsRef.current = { w: 0, h: 0 };
    canvasSizeRef.current = null;
    cancelResizePending();
  }, [cancelResizePending]);

  const resetZoom = useCallback(() => {
    resetZoomRefs();
    setZoomPercent(100);
    drawFrame();
  }, [resetZoomRefs, drawFrame]);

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
  const { imeInputRef, focusImeAt, resetIme, imeHandlers } = useStageIme({
    attachedTabRef,
    sendInput,
  });
  const { clearDragState, resetPointerState, pointerHandlers } = useStagePointer({
    hasFrame,
    attachedTabRef,
    frameSizeRef,
    zoomRef,
    focusImeAt,
    pushMove: inputQueue.pushMove,
    enqueueBoundary: inputQueue.enqueueBoundary,
  });

  const clearMediaAndDrag = useCallback(() => {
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
    clearDragState();
    inputQueue.clear();
  }, [clearDragState, inputQueue]);

  const resetInteractionState = useCallback(() => {
    clearMediaAndDrag();
    paintedRef.current = false;
    setPhase("empty");
    resetPointerState();
    lastTapAtRef.current = 0;
    resetZoomRefs();
    setZoomPercent(100);
    resetIme();
    clearStageCanvas(canvasRef.current);
  }, [clearMediaAndDrag, resetPointerState, resetZoomRefs, resetIme]);

  // 切换会话、Hub、目标页面或断线时立即清理旧画面、拖拽、缩放与输入法状态。
  useLayoutEffect(() => {
    resetInteractionState();
    return clearMediaAndDrag;
  }, [scopeKey, resetInteractionState, clearMediaAndDrag]);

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
        const tabId = next.tabId ?? attachedTabRef.current;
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
      const pulse = cursorPulseRef.current;
      if (!pulse) return;
      const elapsed = performance.now() - pulse.startedAt;
      if (elapsed < 0 || elapsed >= AI_CURSOR_DURATION_MS) {
        cursorPulseRef.current = null;
        drawFrame();
        return;
      }
      drawFrame();
      if (cursorPulseRef.current && canvasRef.current && latestImgRef.current) {
        cursorRafRef.current = window.requestAnimationFrame(tick);
      } else {
        cursorPulseRef.current = null;
      }
    };
    agentPointerSinkRef.current = (pulse) => {
      cursorPulseRef.current = pulse;
      if (cursorRafRef.current === null && canvasRef.current && latestImgRef.current) {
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

  // 画布首次挂载或面板拖拽调宽时 rAF 合并重绘，并在尺寸稳定后补一次高清重绘恢复锐度。
  useLayoutEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    drawFrame();
    const off = observeElementResize(canvas, (entries) => {
      const box = entries[0]?.contentRect;
      canvasSizeRef.current =
        box && box.width > 0 && box.height > 0 ? { width: box.width, height: box.height } : null;
      if (resizeRafRef.current === null) {
        resizeRafRef.current = window.requestAnimationFrame(() => {
          resizeRafRef.current = null;
          drawFrame(true);
        });
      }
      if (resizeSettleTimerRef.current !== null) {
        window.clearTimeout(resizeSettleTimerRef.current);
      }
      resizeSettleTimerRef.current = window.setTimeout(() => {
        resizeSettleTimerRef.current = null;
        drawFrame(false);
      }, RESIZE_SHARPEN_DELAY_MS);
    });
    return () => {
      off();
      cancelResizePending();
    };
  }, [scopeKey, hasImage, drawFrame, cancelResizePending]);

  // 非被动 60Hz rAF 合并滚轮 + 移动端双指缩放/平移/单指滚页与点击手势。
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
            {...imeHandlers}
          />,
          document.body,
        )}
        {hasImage ? (
          <canvas
            ref={canvasRef}
            aria-label={hasFrame ? "浏览器实况" : undefined}
            tabIndex={hasHardwareKeyboard ? 0 : undefined}
            className={styles.cdpCanvas}
            {...pointerHandlers}
            onFocus={
              hasHardwareKeyboard
                ? (e) => {
                    if (attachedTabRef.current && e.relatedTarget !== imeInputRef.current) {
                      imeInputRef.current?.focus({ preventScroll: true });
                    }
                  }
                : undefined
            }
            onContextMenu={(e) => e.preventDefault()}
          />
        ) : (
          <div className={chrome.paneEmpty}>{emptyText ?? "等待画面…"}</div>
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
