// 视图共用的小钩子：定时刷新的当前时间、窄屏判断、点击外部关闭、平滑吐字、拖动调整尺寸。

import {
  useEffect,
  useRef,
  useState,
  type MouseEvent as ReactMouseEvent,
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

/** 点击 ref 之外的区域或触发返回键时关闭（用于弹层）。 */
export function useDismiss(ref: RefObject<HTMLElement | null>, open: boolean, onClose: () => void) {
  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) onClose();
    };
    const offBack = registerBackHandler(() => {
      onClose();
      return true;
    });
    document.addEventListener("mousedown", onDown);
    return () => {
      offBack();
      document.removeEventListener("mousedown", onDown);
    };
  }, [ref, open, onClose]);
}

/** 流式回复时按帧平滑追赶目标文本；非实时文本直接完整显示。 */
export function useSmoothText(target: string, live: boolean): string {
  const [shown, setShown] = useState(() => (live ? 0 : target.length));
  const tracked = useRef(live);
  if (live) tracked.current = true;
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

/** 按下拖动条后跟随鼠标计算新尺寸，松开时提交；返回给拖动条用的 onMouseDown。 */
export function useDragSize(opts: {
  axis: "x" | "y";
  get: () => number;
  apply: (value: number) => void;
  /** 鼠标位移转换为尺寸增量的方向：1 同向，-1 反向。 */
  sign: 1 | -1;
}) {
  return (event: ReactMouseEvent) => {
    if (event.button !== 0) return;
    event.preventDefault();
    const start = opts.axis === "x" ? event.clientX : event.clientY;
    const base = opts.get();
    const onMove = (e: MouseEvent) => {
      const pos = opts.axis === "x" ? e.clientX : e.clientY;
      opts.apply(base + opts.sign * (pos - start));
    };
    const onUp = () => {
      document.removeEventListener("mousemove", onMove);
      document.removeEventListener("mouseup", onUp);
      delete document.body.dataset.dragging;
    };
    document.body.dataset.dragging = opts.axis;
    document.addEventListener("mousemove", onMove);
    document.addEventListener("mouseup", onUp);
  };
}
