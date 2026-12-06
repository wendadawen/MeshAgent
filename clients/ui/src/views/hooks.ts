// 视图共用的小钩子：定时刷新的当前时间、窄屏判断、点击外部关闭、平滑吐字、指针拖动调整尺寸。

import {
  useEffect,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
  type RefObject,
} from "react";
import { registerBackHandler } from "../state/back";

export const clamp = (value: number, min: number, max: number) =>
  Math.max(min, Math.min(max, value));

/** 每隔 ms 毫秒刷新一次的当前时间，用于计时与相对时间。 */
export function useNow(ms: number): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    setNow(Date.now());
    const id = window.setInterval(() => setNow(Date.now()), ms);
    return () => window.clearInterval(id);
  }, [ms]);
  return now;
}

const NARROW_QUERY = "(max-width: 959px)";

export function useNarrow(): boolean {
  const [narrow, setNarrow] = useState(() => window.matchMedia(NARROW_QUERY).matches);
  useEffect(() => {
    const media = window.matchMedia(NARROW_QUERY);
    const onChange = () => setNarrow(media.matches);
    media.addEventListener("change", onChange);
    return () => media.removeEventListener("change", onChange);
  }, []);
  return narrow;
}

/** 点击 ref 之外的区域或触发返回键时关闭（兼容鼠标与触控，同时忽略 Portal 弹层内部点击）。 */
export function useDismiss(ref: RefObject<HTMLElement | null>, open: boolean, onClose: () => void) {
  useEffect(() => {
    if (!open) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (!target) return;
      if (ref.current?.contains(target)) return;
      if (target instanceof Element && target.closest("[data-mesh-popover]")) return;
      onClose();
    };
    const offBack = registerBackHandler(() => {
      onClose();
      return true;
    });
    document.addEventListener("pointerdown", onDown);
    return () => {
      offBack();
      document.removeEventListener("pointerdown", onDown);
    };
  }, [ref, open, onClose]);
}

/** 流式回复时按帧平滑追赶目标文本；非实时文本直接完整显示。 */
export function useSmoothText(target: string, live: boolean): string {
  const [shown, setShown] = useState(() => (live ? 0 : target.length));
  const tracked = useRef(live);
  useEffect(() => {
    if (live) tracked.current = true;
  }, [live]);
  useEffect(() => {
    if (!tracked.current || shown >= target.length) return;
    const id = window.requestAnimationFrame(() => {
      const backlog = target.length - shown;
      setShown(Math.min(target.length, shown + Math.max(2, Math.ceil(backlog / (live ? 10 : 4)))));
    });
    return () => window.cancelAnimationFrame(id);
  }, [target, shown, live]);
  return tracked.current && shown < target.length ? target.slice(0, shown) : target;
}

/** 按下拖动条后跟随指针计算新尺寸（兼容鼠标与触控，卸载或窗口失焦时自动清理监听）。 */
export function useDragSize(opts: {
  axis: "x" | "y";
  get: () => number;
  apply: (value: number) => void;
  /** 指针位移转换为尺寸增量的方向：1 同向，-1 反向。 */
  sign: 1 | -1;
}) {
  const stopRef = useRef<(() => void) | null>(null);
  useEffect(() => () => stopRef.current?.(), []);

  return (event: ReactPointerEvent) => {
    if (event.pointerType === "mouse" && event.button !== 0) return;
    event.preventDefault();
    stopRef.current?.();
    const start = opts.axis === "x" ? event.clientX : event.clientY;
    const base = opts.get();
    const onMove = (e: PointerEvent) => {
      const pos = opts.axis === "x" ? e.clientX : e.clientY;
      opts.apply(base + opts.sign * (pos - start));
    };
    const finish = () => {
      document.removeEventListener("pointermove", onMove);
      document.removeEventListener("pointerup", finish);
      document.removeEventListener("pointercancel", finish);
      window.removeEventListener("blur", finish);
      delete document.body.dataset.dragging;
      stopRef.current = null;
    };
    stopRef.current = finish;
    document.body.dataset.dragging = opts.axis;
    document.addEventListener("pointermove", onMove);
    document.addEventListener("pointerup", finish);
    document.addEventListener("pointercancel", finish);
    window.addEventListener("blur", finish);
  };
}
