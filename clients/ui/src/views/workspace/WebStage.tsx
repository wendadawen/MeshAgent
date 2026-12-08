// 网页实况画面交互舞台：处理防拖拽点击、非被动滚轮合并节流、触控滑动滚动与隐藏 IME 中英文/粘贴输入。

import { type RefObject, useEffect, useRef } from "react";
import { capabilities } from "../../state/connection";
import { reportError } from "../../state/errors";
import { sendCdpInput } from "../../state/workspace";
import { mapStagePoint, SPECIAL_CDP_KEYS } from "./webViewport";
import styles from "./WebTab.module.css";

interface WebStageProps {
  stageRef: RefObject<HTMLDivElement | null>;
  attachedTabRef: RefObject<string | null>;
  frameSrc: string | null;
  frameSize: { width: number; height: number };
}

export function WebStage(props: WebStageProps) {
  const { stageRef, attachedTabRef, frameSrc, frameSize } = props;
  const imgRef = useRef<HTMLImageElement | null>(null);
  const imeInputRef = useRef<HTMLInputElement | null>(null);
  const imeComposingRef = useRef(false);
  const lastTouchScrollAtRef = useRef(0);
  const touchStartRef = useRef<{ x: number; y: number; moved: boolean } | null>(null);
  const frameSizeRef = useRef(frameSize);
  frameSizeRef.current = frameSize;

  // 非被动 wheel / touchmove 监听：阻止外层容器抢滚，并将高频触控板滚轮按 40ms 合并节流避免 RPC 洪峰。
  useEffect(() => {
    const img = imgRef.current;
    if (!img) return;
    let wheelTimer = 0;
    let pendingDx = 0;
    let pendingDy = 0;
    let pendingX = 0;
    let pendingY = 0;

    const flushWheel = () => {
      wheelTimer = 0;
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

    const onWheel = (e: WheelEvent) => {
      if (!attachedTabRef.current) return;
      const pt = mapStagePoint(img, e.clientX, e.clientY, frameSizeRef.current);
      if (!pt) return;
      e.preventDefault();
      pendingX = pt.x;
      pendingY = pt.y;
      pendingDx += e.deltaX;
      pendingDy += e.deltaY;
      if (!wheelTimer) {
        wheelTimer = window.setTimeout(flushWheel, 40);
      }
    };

    const onTouchStart = (e: TouchEvent) => {
      const t = e.touches[0];
      if (!t) return;
      touchStartRef.current = { x: t.clientX, y: t.clientY, moved: false };
    };

    const onTouchMove = (e: TouchEvent) => {
      const id = attachedTabRef.current;
      const t = e.touches[0];
      const prev = touchStartRef.current;
      if (!id || !t || !prev) return;
      const dx = prev.x - t.clientX;
      const dy = prev.y - t.clientY;
      if (Math.abs(dx) > 6 || Math.abs(dy) > 6) {
        e.preventDefault();
        prev.moved = true;
        lastTouchScrollAtRef.current = Date.now();
        prev.x = t.clientX;
        prev.y = t.clientY;
        const pt = mapStagePoint(img, t.clientX, t.clientY, frameSizeRef.current);
        if (pt) {
          pendingX = pt.x;
          pendingY = pt.y;
          pendingDx += dx * 2;
          pendingDy += dy * 2;
          if (!wheelTimer) {
            wheelTimer = window.setTimeout(flushWheel, 40);
          }
        }
      }
    };

    const onTouchEnd = () => {
      touchStartRef.current = null;
      if (wheelTimer) {
        window.clearTimeout(wheelTimer);
        flushWheel();
      }
    };

    img.addEventListener("wheel", onWheel, { passive: false });
    img.addEventListener("touchstart", onTouchStart, { passive: true });
    img.addEventListener("touchmove", onTouchMove, { passive: false });
    img.addEventListener("touchend", onTouchEnd, { passive: true });
    return () => {
      if (wheelTimer) window.clearTimeout(wheelTimer);
      img.removeEventListener("wheel", onWheel);
      img.removeEventListener("touchstart", onTouchStart);
      img.removeEventListener("touchmove", onTouchMove);
      img.removeEventListener("touchend", onTouchEnd);
    };
  }, [attachedTabRef, frameSrc]);

  const handleStageClick = (e: React.MouseEvent<HTMLImageElement>) => {
    if (Date.now() - lastTouchScrollAtRef.current < 280) return;
    const id = attachedTabRef.current;
    if (!id) return;
    const pt = mapStagePoint(e.currentTarget, e.clientX, e.clientY, frameSize);
    if (!pt) return;
    if (capabilities().hasHardwareKeyboard && imeInputRef.current) {
      imeInputRef.current.focus({ preventScroll: true });
    } else {
      e.currentTarget.focus();
    }
    void sendCdpInput(id, { kind: "click", x: pt.x, y: pt.y, button: "left" }).catch(reportError);
  };

  const handleImeKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    const id = attachedTabRef.current;
    if (!id || imeComposingRef.current || e.nativeEvent.isComposing) return;
    if (e.metaKey || e.ctrlKey) return;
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
      {frameSrc ? (
        <img
          ref={imgRef}
          src={frameSrc}
          alt="浏览器实况"
          draggable={false}
          tabIndex={0}
          className={styles.cdpImg}
          onClick={handleStageClick}
        />
      ) : (
        <div className={styles.empty}>等待画面…</div>
      )}
    </div>
  );
}
