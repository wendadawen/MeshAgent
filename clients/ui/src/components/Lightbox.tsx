// 全屏大图预览浮层：支持缩放、钳位拖拽平移、键盘快捷键（忽略修饰键）、破图降级与焦点陷阱。

import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Icon } from "./Icon";
import { registerEscapeHandler, useFocusTrap } from "./overlayCore";
import { useBackdropDismiss, useRegisterOverlayMask } from "./overlayMask";
import styles from "./overlays.module.css";

const LB_MIN_ZOOM = 1;
const LB_MAX_ZOOM = 4;
const LB_ZOOM_STEP = 0.5;

export function Lightbox(props: { src: string; onClose: () => void; onDownload?: () => void }) {
  const { onClose, onDownload } = props;
  const boxRef = useRef<HTMLDivElement>(null);
  const imgRef = useRef<HTMLImageElement>(null);
  const backdrop = useBackdropDismiss(() => closeRef.current());
  const movedRef = useRef(false);
  const lastClickZoomAtRef = useRef(0);
  const dragRef = useRef<{
    pointerId: number;
    startX: number;
    startY: number;
    originX: number;
    originY: number;
  } | null>(null);
  const [view, setView] = useState({ scale: 1, pan: { x: 0, y: 0 } });
  const { scale, pan } = view;
  const [imgError, setImgError] = useState(false);
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  useRegisterOverlayMask(true);

  const clampPan = useCallback((x: number, y: number, curScale: number) => {
    if (curScale <= LB_MIN_ZOOM) return { x: 0, y: 0 };
    const box = boxRef.current;
    const img = imgRef.current;
    const bw = box?.clientWidth || window.innerWidth || 800;
    const bh = box?.clientHeight || window.innerHeight || 600;
    const iw = img?.offsetWidth || bw * 0.8;
    const ih = img?.offsetHeight || bh * 0.8;
    const maxX = Math.max(0, (iw * curScale - bw * 0.6) / 2);
    const maxY = Math.max(0, (ih * curScale - bh * 0.6) / 2);
    return {
      x: Math.max(-maxX, Math.min(maxX, Math.round(x))),
      y: Math.max(-maxY, Math.min(maxY, Math.round(y))),
    };
  }, []);

  const setPan = useCallback((next: { x: number; y: number }) => {
    setView((cur) => (cur.pan.x === next.x && cur.pan.y === next.y ? cur : { ...cur, pan: next }));
  }, []);

  const setZoom = useCallback(
    (next: number | ((cur: number) => number)) => {
      setView((cur) => {
        const raw = typeof next === "function" ? next(cur.scale) : next;
        const clamped = Math.min(LB_MAX_ZOOM, Math.max(LB_MIN_ZOOM, Math.round(raw * 100) / 100));
        const nextPan =
          clamped <= LB_MIN_ZOOM ? { x: 0, y: 0 } : clampPan(cur.pan.x, cur.pan.y, clamped);
        if (clamped === cur.scale && nextPan.x === cur.pan.x && nextPan.y === cur.pan.y) {
          return cur;
        }
        return { scale: clamped, pan: nextPan };
      });
    },
    [clampPan],
  );

  useEffect(() => {
    dragRef.current = null;
    setView({ scale: 1, pan: { x: 0, y: 0 } });
    setImgError(false);
  }, [props.src]);

  useLayoutEffect(() => {
    const img = imgRef.current;
    if (!img) return;
    img.style.transform =
      scale === 1 && pan.x === 0 && pan.y === 0
        ? ""
        : `translate(${pan.x}px, ${pan.y}px) scale(${scale})`;
    img.style.cursor = scale > 1 ? "grab" : "zoom-in";
  }, [scale, pan, imgError]);

  useFocusTrap(boxRef, true);
  useEffect(() => {
    const offEscape = registerEscapeHandler(() => {
      closeRef.current();
      return true;
    }, 3);
    return () => {
      offEscape();
    };
  }, []);

  useEffect(() => {
    const box = boxRef.current;
    if (!box) return;
    const onWheel = (e: WheelEvent) => {
      if (!e.ctrlKey && !e.metaKey) return;
      if (e.deltaY === 0) return;
      e.preventDefault();
      if (imgError) return;
      setZoom((cur) => cur + (e.deltaY < 0 ? 0.25 : -0.25));
    };
    box.addEventListener("wheel", onWheel, { passive: false });
    return () => box.removeEventListener("wheel", onWheel);
  }, [setZoom, imgError]);

  return createPortal(
    <div
      ref={boxRef}
      tabIndex={-1}
      className={styles.lightbox}
      role="dialog"
      aria-modal="true"
      aria-label="图片预览"
      onKeyDown={(e) => {
        if (e.ctrlKey || e.metaKey || e.altKey || imgError) return;
        if (e.key === "+" || e.key === "=") {
          e.preventDefault();
          setZoom((cur) => cur + LB_ZOOM_STEP);
        } else if (e.key === "-" || e.key === "_") {
          e.preventDefault();
          setZoom((cur) => cur - LB_ZOOM_STEP);
        } else if (e.key === "0") {
          e.preventDefault();
          setView({ scale: 1, pan: { x: 0, y: 0 } });
        }
      }}
      onPointerDown={backdrop.onPointerDown}
      onPointerCancel={() => {
        backdrop.onPointerCancel();
        dragRef.current = null;
      }}
      onClick={backdrop.onClick}
    >
      {imgError ? (
        <div className={styles.lbFallback} role="alert">
          <Icon name="alert" size={24} />
          <span>图片加载失败</span>
        </div>
      ) : (
        <img
          ref={imgRef}
          src={props.src}
          alt=""
          data-zoom={String(scale)}
          draggable={false}
          onError={() => setImgError(true)}
          onClick={(e) => {
            if (movedRef.current) {
              movedRef.current = false;
              return;
            }
            if (scale === LB_MIN_ZOOM) {
              e.stopPropagation();
              lastClickZoomAtRef.current = Date.now();
              setZoom(2);
            }
          }}
          onDoubleClick={() => {
            if (movedRef.current) {
              movedRef.current = false;
              return;
            }
            if (lastClickZoomAtRef.current > 0 && Date.now() - lastClickZoomAtRef.current < 500) {
              lastClickZoomAtRef.current = 0;
              return;
            }
            lastClickZoomAtRef.current = 0;
            setZoom((cur) => (cur > 1 ? 1 : 2));
          }}
          onPointerDown={(e) => {
            backdrop.onPointerCancel();
            movedRef.current = false;
            if (e.button !== 0 || scale <= 1) return;
            e.preventDefault();
            e.stopPropagation();
            dragRef.current = {
              pointerId: e.pointerId,
              startX: e.clientX,
              startY: e.clientY,
              originX: pan.x,
              originY: pan.y,
            };
            e.currentTarget.setPointerCapture?.(e.pointerId);
          }}
          onPointerMove={(e) => {
            const drag = dragRef.current;
            if (!drag || drag.pointerId !== e.pointerId) return;
            const dx = e.clientX - drag.startX;
            const dy = e.clientY - drag.startY;
            if (Math.abs(dx) > 3 || Math.abs(dy) > 3) movedRef.current = true;
            setPan(clampPan(drag.originX + dx, drag.originY + dy, scale));
          }}
          onPointerUp={(e) => {
            if (dragRef.current?.pointerId === e.pointerId) {
              dragRef.current = null;
            }
          }}
          onPointerCancel={() => {
            dragRef.current = null;
          }}
        />
      )}
      <div className={styles.lbActs}>
        <button
          type="button"
          className={styles.lbBtn}
          aria-label="缩小"
          title="缩小（-）"
          disabled={imgError || scale <= LB_MIN_ZOOM}
          onClick={() => setZoom((cur) => cur - LB_ZOOM_STEP)}
        >
          <span aria-hidden="true">−</span>
        </button>
        <button
          type="button"
          className={styles.lbBtn}
          aria-label="重置缩放"
          title="重置缩放（0）"
          disabled={imgError || (scale === LB_MIN_ZOOM && pan.x === 0 && pan.y === 0)}
          onClick={() => setView({ scale: 1, pan: { x: 0, y: 0 } })}
        >
          <Icon name="refresh" size={16} />
        </button>
        <button
          type="button"
          className={styles.lbBtn}
          aria-label="放大"
          title="放大（+）"
          disabled={imgError || scale >= LB_MAX_ZOOM}
          onClick={() => setZoom((cur) => cur + LB_ZOOM_STEP)}
        >
          <Icon name="plus" size={18} />
        </button>
        {onDownload ? (
          <button
            type="button"
            className={styles.lbBtn}
            aria-label="保存图片"
            title="保存到下载"
            disabled={imgError}
            onClick={onDownload}
          >
            <Icon name="download" size={18} />
          </button>
        ) : null}
        <button type="button" className={styles.lbBtn} aria-label="关闭" onClick={onClose}>
          <Icon name="x" size={18} />
        </button>
      </div>
    </div>,
    document.body,
  );
}
