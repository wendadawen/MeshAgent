// 图片内联缩放与平移视图：支持 Ctrl/Cmd+滚轮、双指捏合（25%–500%）、放大拖拽与双击切换适应窗口 / 实际尺寸。

import { useCallback, useEffect, useRef, useState } from "react";
import { observeElementResize } from "../../components/asyncHooks";
import { Icon } from "../../components/Icon";
import { Button, IconButton } from "../../components/controls";
import styles from "./ImageZoomView.module.css";

export const MIN_IMAGE_ZOOM = 0.25;
export const MAX_IMAGE_ZOOM = 5;
const ZOOM_STEP = 0.25;

/** 将缩放比率钳制在安全区间 [25%, 500%] 内并保留两位小数；±Infinity 分别钳至上下界，NaN 回落为 1。 */
export function clampImageZoom(scale: number): number {
  if (Number.isNaN(scale)) return 1;
  if (scale === Number.POSITIVE_INFINITY) return MAX_IMAGE_ZOOM;
  if (scale === Number.NEGATIVE_INFINITY) return MIN_IMAGE_ZOOM;
  return Math.round(Math.min(MAX_IMAGE_ZOOM, Math.max(MIN_IMAGE_ZOOM, scale)) * 100) / 100;
}

/** 将平移偏移限制在容器与图片真实溢出余量内，拦截 NaN/Infinity，防止放大拖出视野露出空白。 */
export function clampImagePan(
  pan: { x: number; y: number },
  scale: number,
  viewport: { width: number; height: number },
  image?: { width: number; height: number },
): { x: number; y: number } {
  const safeScale = clampImageZoom(scale);
  const vw = Number.isFinite(viewport.width) ? Math.max(0, viewport.width) : 0;
  const vh = Number.isFinite(viewport.height) ? Math.max(0, viewport.height) : 0;
  const hasImage = Boolean(
    image &&
    Number.isFinite(image.width) &&
    image.width > 0 &&
    Number.isFinite(image.height) &&
    image.height > 0,
  );
  const maxX = hasImage
    ? Math.max(0, (image!.width * safeScale - vw) / 2)
    : Math.max(vw * 0.5, vw * safeScale * 0.75);
  const maxY = hasImage
    ? Math.max(0, (image!.height * safeScale - vh) / 2)
    : Math.max(vh * 0.5, vh * safeScale * 0.75);
  const px = Number.isFinite(pan.x) ? pan.x : pan.x === Number.POSITIVE_INFINITY ? maxX : -maxX;
  const py = Number.isFinite(pan.y) ? pan.y : pan.y === Number.POSITIVE_INFINITY ? maxY : -maxY;
  const x = Number.isNaN(pan.x) ? 0 : Math.min(maxX, Math.max(-maxX, px));
  const y = Number.isNaN(pan.y) ? 0 : Math.min(maxY, Math.max(-maxY, py));
  return {
    x: Object.is(x, -0) ? 0 : x,
    y: Object.is(y, -0) ? 0 : y,
  };
}

/** 获取当前缩放模式对应的未缩放基准尺寸（actual 取原始尺寸，fit 取实测渲染尺寸或按视口等比推算）。 */
function measureBaseImageSize(
  img: HTMLImageElement | null,
  targetMode: "fit" | "actual",
  viewport: { width: number; height: number },
): { width: number; height: number } | undefined {
  if (!img) return undefined;
  const natW = img.naturalWidth;
  const natH = img.naturalHeight;
  if (targetMode === "actual") {
    const width = natW || img.offsetWidth || img.clientWidth;
    const height = natH || img.offsetHeight || img.clientHeight;
    return width > 0 && height > 0 ? { width, height } : undefined;
  }
  const layoutW = img.offsetWidth || img.clientWidth;
  const layoutH = img.offsetHeight || img.clientHeight;
  if (layoutW > 0 && layoutH > 0) return { width: layoutW, height: layoutH };
  if (natW > 0 && natH > 0 && viewport.width > 0 && viewport.height > 0) {
    const fitRatio = Math.min(1, viewport.width / natW, viewport.height / natH);
    return { width: natW * fitRatio, height: natH * fitRatio };
  }
  return undefined;
}

interface PointerPoint {
  x: number;
  y: number;
}

function pointerDistance(a: PointerPoint, b: PointerPoint): number {
  return Math.hypot(a.x - b.x, a.y - b.y);
}

export function ImageZoomView(props: {
  src: string;
  alt: string;
  meta: string;
  onOpenLightbox?: () => void;
}) {
  const { src, alt, meta, onOpenLightbox } = props;
  const [mode, setMode] = useState<"fit" | "actual">("fit");
  const [scale, setScale] = useState(1);
  const [pan, setPan] = useState({ x: 0, y: 0 });
  const [panning, setPanning] = useState(false);
  const [loadError, setLoadError] = useState(false);

  const viewportRef = useRef<HTMLDivElement>(null);
  const imgRef = useRef<HTMLImageElement>(null);
  const scaleRef = useRef(1);
  const modeRef = useRef<"fit" | "actual">("fit");
  const panRef = useRef({ x: 0, y: 0 });
  const pointersRef = useRef<Map<number, PointerPoint>>(new Map());
  const pinchRef = useRef<{
    startDist: number;
    startScale: number;
    startMode: "fit" | "actual";
  } | null>(null);
  const dragRef = useRef<{ startX: number; startY: number; baseX: number; baseY: number } | null>(
    null,
  );

  scaleRef.current = scale;
  modeRef.current = mode;
  panRef.current = pan;

  // 切换图片资源时彻底重置缩放、平移与全部进行中的触控/拖拽手势引用。
  useEffect(() => {
    pointersRef.current.clear();
    pinchRef.current = null;
    dragRef.current = null;
    setPanning(false);
    setLoadError(false);
    setMode("fit");
    setScale(1);
    setPan({ x: 0, y: 0 });
  }, [src]);

  // 视口尺寸变化（如进入/退出全屏、分栏拖拽）时重新钳制平移偏移，避免图片滞留越界。
  useEffect(() => {
    const vp = viewportRef.current;
    if (!vp) return;
    return observeElementResize(vp, () => {
      const vpSize = { width: vp.clientWidth, height: vp.clientHeight };
      if (vpSize.width <= 0 || vpSize.height <= 0) return;
      const imgSize = measureBaseImageSize(imgRef.current, modeRef.current, vpSize);
      setPan((prev) => {
        const next = clampImagePan(prev, scaleRef.current, vpSize, imgSize);
        return next.x === prev.x && next.y === prev.y ? prev : next;
      });
    });
  }, []);

  // 通过直接 DOM ref 应用动态缩放与平移，避免在 JSX 中使用内联样式对象。
  useEffect(() => {
    const img = imgRef.current;
    if (!img) return;
    if (mode === "fit" && scale === 1 && pan.x === 0 && pan.y === 0) {
      img.style.transform = "";
      return;
    }
    img.style.transform = `translate3d(${pan.x}px, ${pan.y}px, 0) scale(${scale})`;
  }, [mode, scale, pan]);

  const applyZoom = useCallback((nextScale: number, nextMode: "fit" | "actual" = "actual") => {
    const clamped = clampImageZoom(nextScale);
    // 同步更新 ref，避免同一批连续 Ctrl+滚轮或捏合读到陈旧缩放比丢步。
    scaleRef.current = clamped;
    modeRef.current = nextMode;
    setMode(nextMode);
    setScale(clamped);
    if (nextMode === "fit" && clamped <= 1) {
      panRef.current = { x: 0, y: 0 };
      setPan({ x: 0, y: 0 });
      return;
    }
    const vp = viewportRef.current;
    if (vp) {
      const vpSize = {
        width: vp.clientWidth || 600,
        height: vp.clientHeight || 400,
      };
      const imgSize = measureBaseImageSize(imgRef.current, nextMode, vpSize);
      setPan((prev) => {
        const next = clampImagePan(prev, clamped, vpSize, imgSize);
        panRef.current = next;
        return next;
      });
    }
  }, []);

  const resetFit = useCallback(() => {
    modeRef.current = "fit";
    scaleRef.current = 1;
    panRef.current = { x: 0, y: 0 };
    setMode("fit");
    setScale(1);
    setPan({ x: 0, y: 0 });
  }, []);

  const setActual = useCallback(() => {
    modeRef.current = "actual";
    scaleRef.current = 1;
    panRef.current = { x: 0, y: 0 };
    setMode("actual");
    setScale(1);
    setPan({ x: 0, y: 0 });
  }, []);

  const toggleFitActual = useCallback(() => {
    if (loadError) return;
    if (modeRef.current === "fit" && scaleRef.current === 1) {
      setActual();
    } else {
      resetFit();
    }
  }, [loadError, resetFit, setActual]);

  // 绑定非被动 wheel 监听：仅拦截 Ctrl/Cmd + 滚轮（含触控板双指捏合），不劫持整页滚动。
  useEffect(() => {
    const el = viewportRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (!e.ctrlKey && !e.metaKey) return;
      // 忽略横向滚轮（deltaY === 0），防止误落入缩小分支。
      if (e.deltaY === 0 || loadError) return;
      e.preventDefault();
      e.stopPropagation();
      const factor = e.deltaY < 0 ? 1.12 : 1 / 1.12;
      applyZoom(scaleRef.current * factor, modeRef.current);
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, [applyZoom, loadError]);

  const canPan = !loadError && (mode === "actual" || scale > 1);

  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (loadError) return;
    if (e.button !== 0 && e.pointerType === "mouse") return;
    const target = e.currentTarget;
    try {
      target.setPointerCapture?.(e.pointerId);
    } catch {
      // 忽略虚拟或不支持 capture 的指针事件
    }
    pointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });

    if (pointersRef.current.size >= 2) {
      // 双指落下即终止单指拖拽，即使初始两点重合（dist === 0）也不能让第二指误触发拖拽。
      dragRef.current = null;
      setPanning(false);
      const pts = [...pointersRef.current.values()];
      const a = pts[0];
      const b = pts[1];
      if (a && b) {
        const dist = pointerDistance(a, b);
        if (dist > 0) {
          pinchRef.current = {
            startDist: dist,
            startScale: scaleRef.current,
            startMode: modeRef.current,
          };
        }
      }
      return;
    }

    if (pointersRef.current.size === 1 && canPan) {
      dragRef.current = {
        startX: e.clientX,
        startY: e.clientY,
        baseX: panRef.current.x,
        baseY: panRef.current.y,
      };
      setPanning(true);
    }
  };

  const onPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    if (loadError || !pointersRef.current.has(e.pointerId)) return;
    pointersRef.current.set(e.pointerId, { x: e.clientX, y: e.clientY });

    if (pointersRef.current.size >= 2 && pinchRef.current) {
      const pts = [...pointersRef.current.values()];
      const a = pts[0];
      const b = pts[1];
      if (a && b) {
        const dist = pointerDistance(a, b);
        const ratio = dist / pinchRef.current.startDist;
        applyZoom(pinchRef.current.startScale * ratio, pinchRef.current.startMode);
      }
      return;
    }

    if (dragRef.current) {
      const dx = e.clientX - dragRef.current.startX;
      const dy = e.clientY - dragRef.current.startY;
      const vp = viewportRef.current;
      const vpSize = {
        width: vp?.clientWidth || 600,
        height: vp?.clientHeight || 400,
      };
      const imgSize = measureBaseImageSize(imgRef.current, modeRef.current, vpSize);
      const next = clampImagePan(
        { x: dragRef.current.baseX + dx, y: dragRef.current.baseY + dy },
        scaleRef.current,
        vpSize,
        imgSize,
      );
      setPan(next);
    }
  };

  const releasePointer = (e: React.PointerEvent<HTMLDivElement>) => {
    pointersRef.current.delete(e.pointerId);
    if (pointersRef.current.size < 2) {
      pinchRef.current = null;
    }
    if (pointersRef.current.size === 0) {
      dragRef.current = null;
      setPanning(false);
    }
  };

  const zoomPercent = Math.round(scale * 100);
  const viewportCls = [
    styles.viewport,
    canPan ? styles.viewportPan : "",
    panning ? styles.viewportPanning : "",
  ]
    .filter(Boolean)
    .join(" ");

  const handleImgError = () => {
    pointersRef.current.clear();
    pinchRef.current = null;
    dragRef.current = null;
    setPanning(false);
    setLoadError(true);
  };

  const handleViewportKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    if (loadError || e.metaKey || e.ctrlKey || e.altKey) return;
    if (e.key === "+" || e.key === "=") {
      e.preventDefault();
      applyZoom(scaleRef.current + ZOOM_STEP, modeRef.current);
    } else if (e.key === "-" || e.key === "_") {
      e.preventDefault();
      applyZoom(scaleRef.current - ZOOM_STEP, modeRef.current);
    } else if (e.key === "0") {
      e.preventDefault();
      resetFit();
    }
  };

  return (
    <div className={styles.root}>
      <div
        ref={viewportRef}
        className={viewportCls}
        tabIndex={0}
        data-zoom-mode={mode}
        data-zoom-percent={zoomPercent}
        onKeyDown={handleViewportKeyDown}
        onDoubleClick={toggleFitActual}
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={releasePointer}
        onPointerCancel={releasePointer}
        onLostPointerCapture={releasePointer}
      >
        {loadError ? (
          <div className={styles.errorText} role="alert">
            图片加载失败
          </div>
        ) : (
          <img
            ref={imgRef}
            src={src}
            alt={alt}
            draggable={false}
            className={`${styles.img} ${mode === "fit" ? styles.imgFit : styles.imgActual}`}
            onError={handleImgError}
          />
        )}
      </div>

      <div className={styles.toolbar} role="toolbar" aria-label="图片缩放工具栏">
        <span className={styles.meta} title={meta}>
          {meta}
        </span>
        <span className={`${styles.divider} ${styles.metaDivider}`} aria-hidden="true" />
        <Button
          size="xs"
          variant="ghost"
          className={styles.stepBtn}
          aria-label="缩小图片"
          disabled={loadError || scale <= MIN_IMAGE_ZOOM}
          onClick={() => applyZoom(scale - ZOOM_STEP, mode)}
        >
          −
        </Button>
        <span className={styles.ratio} aria-live="polite">
          {zoomPercent}%
        </span>
        <Button
          size="xs"
          variant="ghost"
          className={styles.stepBtn}
          aria-label="放大图片"
          disabled={loadError || scale >= MAX_IMAGE_ZOOM}
          onClick={() => applyZoom(scale + ZOOM_STEP, mode)}
        >
          +
        </Button>
        <span className={styles.divider} aria-hidden="true" />
        <Button
          size="xs"
          variant="ghost"
          disabled={loadError}
          className={
            mode === "fit" && scale === 1
              ? `${styles.pillBtn} ${styles.pillBtnActive}`
              : styles.pillBtn
          }
          aria-pressed={mode === "fit" && scale === 1}
          onClick={resetFit}
        >
          适应
        </Button>
        <Button
          size="xs"
          variant="ghost"
          disabled={loadError}
          className={
            mode === "actual" && scale === 1
              ? `${styles.pillBtn} ${styles.pillBtnActive}`
              : styles.pillBtn
          }
          title="100% 原始尺寸"
          aria-pressed={mode === "actual" && scale === 1}
          onClick={setActual}
        >
          原寸
        </Button>
        {onOpenLightbox ? (
          <>
            <span className={styles.divider} aria-hidden="true" />
            <IconButton
              size="sm"
              className={styles.lightboxBtn}
              title="全屏查看图片"
              disabled={loadError}
              onClick={onOpenLightbox}
            >
              <Icon name="maximize" size={13} />
            </IconButton>
          </>
        ) : null}
      </div>
    </div>
  );
}
