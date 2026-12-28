// 指针拖动调整尺寸钩子：拖动期间直改 CSS 变量避免高频落盘，支持持有者令牌防串清与断连/卸载安全取消。

import {
  useCallback,
  useEffect,
  useRef,
  type PointerEvent as ReactPointerEvent,
  type RefObject,
} from "react";

let activeDragToken: symbol | null = null;

function clearDraggingFor(token: symbol) {
  if (activeDragToken !== token) return;
  activeDragToken = null;
  if (typeof document !== "undefined") {
    delete document.body.dataset.dragging;
  }
}

export interface DragSizeOptions {
  axis: "x" | "y";
  get: () => number;
  apply: (value: number) => void;
  /** 可选：松手时以最终值落盘持久化。 */
  commit?: (value: number) => void;
  /** 指针位移转换为尺寸增量的方向：1 同向，-1 反向。 */
  sign: 1 | -1;
  /** 为 true 时禁止启动新拖动，并立即中止正在进行的拖动（不落盘）。 */
  disabled?: boolean;
}

/** 按下拖动条后跟随指针计算新尺寸（松手一次落盘；卸载或禁用时中止且不提交）。 */
export function useDragSize(opts: DragSizeOptions) {
  const stopRef = useRef<(() => void) | null>(null);
  const releaseRafRef = useRef<number | null>(null);
  const tokenRef = useRef<symbol | null>(null);

  const abortActive = (cancelRaf: boolean) => {
    if (cancelRaf && releaseRafRef.current !== null) {
      window.cancelAnimationFrame(releaseRafRef.current);
      releaseRafRef.current = null;
    }
    stopRef.current?.();
    if (tokenRef.current !== null) {
      clearDraggingFor(tokenRef.current);
      tokenRef.current = null;
    }
  };

  useEffect(() => {
    if (opts.disabled) abortActive(true);
  }, [opts.disabled]);

  useEffect(
    () => () => {
      abortActive(true);
    },
    [],
  );

  return (event: ReactPointerEvent) => {
    if (opts.disabled) return;
    if (event.pointerType === "mouse" && event.button !== 0) return;
    event.preventDefault();
    abortActive(true);

    const target = event.currentTarget instanceof Element ? event.currentTarget : null;
    const pointerId = event.pointerId;
    try {
      target?.setPointerCapture?.(pointerId);
    } catch {
      // 忽略虚拟/不支持 capture 的指针
    }
    const token = Symbol("mesh-drag");
    tokenRef.current = token;
    activeDragToken = token;

    const start = opts.axis === "x" ? event.clientX : event.clientY;
    const base = opts.get();
    let latest = base;
    let moved = false;
    let cleaned = false;

    const onMove = (e: PointerEvent) => {
      if (e.pointerId !== pointerId || cleaned) return;
      const pos = opts.axis === "x" ? e.clientX : e.clientY;
      latest = base + opts.sign * (pos - start);
      moved = true;
      opts.apply(latest);
    };

    const cleanup = (deferClearDragging: boolean, shouldCommit: boolean) => {
      if (cleaned) return;
      cleaned = true;
      document.removeEventListener("pointermove", onMove);
      document.removeEventListener("pointerup", onUp);
      document.removeEventListener("pointercancel", onUp);
      window.removeEventListener("blur", onBlur);
      try {
        target?.releasePointerCapture?.(pointerId);
      } catch {
        // 忽略已释放的指针
      }
      stopRef.current = null;
      try {
        if (shouldCommit && moved) opts.commit?.(latest);
      } finally {
        if (deferClearDragging) {
          // 延后一帧移除 data-dragging，让同步落盘的 :root CSS 变量先生效再恢复过渡动画。
          releaseRafRef.current = window.requestAnimationFrame(() => {
            releaseRafRef.current = null;
            clearDraggingFor(token);
            if (tokenRef.current === token) tokenRef.current = null;
          });
        } else {
          clearDraggingFor(token);
          if (tokenRef.current === token) tokenRef.current = null;
        }
      }
    };

    const onUp = (e: PointerEvent) => {
      if (e.pointerId !== pointerId) return;
      cleanup(true, true);
    };
    const onBlur = () => cleanup(true, true);

    stopRef.current = () => cleanup(false, false);
    document.body.dataset.dragging = opts.axis;
    document.addEventListener("pointermove", onMove);
    document.addEventListener("pointerup", onUp);
    document.addEventListener("pointercancel", onUp);
    window.addEventListener("blur", onBlur);
  };
}

export interface SplitPaneDragOptions {
  containerRef: RefObject<HTMLElement | null>;
  cssVar: string;
  min: number;
  max: number;
  reserveRight?: number;
  disabled?: boolean;
  getWidth: () => number;
  commitWidth: (width: number) => void;
}

/** 宽屏双栏工作台（左树/左图谱 ↔ 右代码/右 Diff）通用的中缝拖动调宽 Hook：rAF 直改 CSS 变量、松手单次持久化。 */
export function useSplitPaneDrag(opts: SplitPaneDragOptions) {
  const {
    containerRef,
    cssVar,
    min,
    max,
    reserveRight = 320,
    disabled,
    getWidth,
    commitWidth,
  } = opts;
  const rafRef = useRef<number | null>(null);
  const pendingRef = useRef(0);

  useEffect(
    () => () => {
      if (rafRef.current !== null) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
    },
    [],
  );

  const clampWidth = useCallback(
    (w: number) => {
      const total = containerRef.current?.getBoundingClientRect().width ?? 0;
      const cap = total > 0 ? Math.min(max, Math.max(min, total - reserveRight)) : max;
      return Math.max(min, Math.min(cap, Math.round(w)));
    },
    [containerRef, min, max, reserveRight],
  );

  return useDragSize({
    axis: "x",
    sign: 1,
    disabled,
    get: getWidth,
    apply: (w) => {
      pendingRef.current = clampWidth(w);
      if (rafRef.current !== null) return;
      rafRef.current = window.requestAnimationFrame(() => {
        rafRef.current = null;
        containerRef.current?.style.setProperty(cssVar, `${pendingRef.current}px`);
      });
    },
    commit: (w) => {
      if (rafRef.current !== null) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
      const next = clampWidth(w);
      document.documentElement.style.setProperty(cssVar, `${next}px`);
      containerRef.current?.style.removeProperty(cssVar);
      commitWidth(next);
    },
  });
}
