// 视图共用的小钩子：定时刷新的当前时间、窄屏判断、点击外部关闭、平滑吐字、指针拖动调整尺寸。

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type PointerEvent as ReactPointerEvent,
  type RefObject,
} from "react";
import { useSlotGuard, type SlotGuard } from "../components/asyncHooks";
import { registerEscapeHandler, suppressNextClick } from "../components/overlays";
import { BACK_PRIORITY, registerBackHandler } from "../state/back";
import { currentHubEpoch, isHubEpoch } from "../state/connection";
import { NARROW_MEDIA_QUERY } from "../state/format";
import { useMesh } from "../state/store";

export const clamp = (value: number, min: number, max: number) =>
  Math.max(min, Math.min(max, value));

/** 绑定当前 Hub 代际（及可选 hubId）的分槽位防竞态守卫，切 Hub 后在途回包自动失效。 */
export function useHubSlotGuard<K extends string = string>(hubId?: string | null): SlotGuard<K> {
  const base = useSlotGuard<K>();
  const hubRef = useRef(hubId);
  hubRef.current = hubId;
  return useMemo(
    () => ({
      ...base,
      begin: (slot: K) => {
        const isCurrent = base.begin(slot);
        const epoch = currentHubEpoch();
        const pinnedHub = hubRef.current;
        return () =>
          isCurrent() &&
          isHubEpoch(epoch) &&
          (pinnedHub === undefined || useMesh.getState().hubId === pinnedHub);
      },
    }),
    [base],
  );
}

interface SharedClock {
  now: number;
  timer: number | null;
  listeners: Set<() => void>;
}

const clocks = new Map<number, SharedClock>();

function getSharedClock(ms: number): SharedClock {
  let entry = clocks.get(ms);
  if (!entry) {
    entry = { now: Date.now(), timer: null, listeners: new Set() };
    clocks.set(ms, entry);
  }
  return entry;
}

const noopSubscribe = () => () => undefined;

/** 共享单例时钟：相同刷新周期的所有组件复用同一个定时器，`ms = null` 时冻结在最近一次时刻而不回跳。 */
export function useNow(ms: number | null): number {
  const lastNow = useRef(Date.now());
  const subscribe = useCallback(
    (onStoreChange: () => void) => {
      if (ms === null || ms <= 0) return noopSubscribe();
      const clock = getSharedClock(ms);
      if (clock.timer === null) {
        clock.now = Date.now();
        clock.timer = window.setInterval(() => {
          clock.now = Date.now();
          clock.listeners.forEach((fn) => fn());
        }, ms);
      }
      clock.listeners.add(onStoreChange);
      return () => {
        clock.listeners.delete(onStoreChange);
        if (clock.listeners.size === 0 && clock.timer !== null) {
          window.clearInterval(clock.timer);
          clock.timer = null;
          clocks.delete(ms);
        }
      };
    },
    [ms],
  );
  const getSnapshot = useCallback(
    () => (ms === null || ms <= 0 ? lastNow.current : getSharedClock(ms).now),
    [ms],
  );
  const now = useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
  lastNow.current = now;
  return now;
}

const MAX_TIMEOUT_MS = 2_147_483_000;

/** 按文本真实跳变边界单次调度定时器，仅在当前叶节点就地更新文本，不触发整条会话列表重绘。 */
export function useScheduledText(
  compute: (now: number) => string,
  nextDelay: (now: number) => number | null,
  active = true,
): string {
  const [text, setText] = useState(() => compute(Date.now()));

  useEffect(() => {
    if (!active) return;
    let timer: number | null = null;
    const clear = () => {
      if (timer !== null) {
        window.clearTimeout(timer);
        timer = null;
      }
    };
    const refresh = () => {
      clear();
      const now = Date.now();
      const next = compute(now);
      setText((prev) => (prev === next ? prev : next));
      const delay = nextDelay(now);
      if (delay !== null && Number.isFinite(delay)) {
        timer = window.setTimeout(refresh, Math.max(50, Math.min(delay, MAX_TIMEOUT_MS)));
      }
    };
    refresh();
    const onVis = () => {
      if (typeof document === "undefined" || !document.hidden) refresh();
    };
    if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVis);
    return () => {
      clear();
      if (typeof document !== "undefined") document.removeEventListener("visibilitychange", onVis);
    };
  }, [active, compute, nextDelay]);

  return text;
}

/** 高危操作的二次点击内联确认钩子：首次点击进入待确认态并在 timeoutMs 后自动复位。 */
export function useConfirmAction(timeoutMs = 4000) {
  const [armed, setArmed] = useState<string | null>(null);
  const timerRef = useRef(0);
  useEffect(() => () => window.clearTimeout(timerRef.current), []);

  const disarm = useCallback(() => {
    window.clearTimeout(timerRef.current);
    timerRef.current = 0;
    setArmed(null);
  }, []);

  const trigger = useCallback(
    (key: string, action: () => void | Promise<unknown>) => {
      if (armed === key) {
        disarm();
        void action();
        return;
      }
      setArmed(key);
      window.clearTimeout(timerRef.current);
      timerRef.current = window.setTimeout(() => {
        timerRef.current = 0;
        setArmed(null);
      }, timeoutMs);
    },
    [armed, disarm, timeoutMs],
  );

  return { armed, trigger, disarm };
}

export function useNarrow(): boolean {
  const [narrow, setNarrow] = useState(() => window.matchMedia(NARROW_MEDIA_QUERY).matches);
  useEffect(() => {
    const media = window.matchMedia(NARROW_MEDIA_QUERY);
    const onChange = () => setNarrow(media.matches);
    media.addEventListener("change", onChange);
    return () => media.removeEventListener("change", onChange);
  }, []);
  return narrow;
}

// 异步核查结束时可能已有另一个菜单打开。切到模态操作前先收起旧菜单，
// 不能仅靠提高遮罩层级，否则菜单仍会抢占键盘和系统返回。
const openMenus = new Set<() => void>();

export function useModalBack(onClose: () => void, open = true) {
  const close = useRef(onClose);
  close.current = onClose;
  useLayoutEffect(() => {
    if (!open) return;
    for (const dismiss of openMenus) dismiss();
  }, [open]);
  useEffect(() => {
    if (!open) return;
    return registerBackHandler(() => {
      close.current();
      return true;
    }, BACK_PRIORITY.modal);
  }, [open]);
}

/** 点击 ref 之外的区域或触发返回键时关闭（兼容鼠标与触控，同时忽略 Portal 弹层内部点击）。 */
export function useDismiss(ref: RefObject<HTMLElement | null>, open: boolean, onClose: () => void) {
  // 回调更新不应重新入栈，避免背景弹层因重绘跳到前面。
  const close = useRef(onClose);
  close.current = onClose;
  useEffect(() => {
    if (!open) return;
    const dismiss = () => close.current();
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (!target) return;
      if (ref.current?.contains(target)) return;
      if (target instanceof Element && target.closest("[data-mesh-popover]")) return;
      suppressNextClick(e);
      dismiss();
    };
    openMenus.add(dismiss);
    const offEscape = registerEscapeHandler(() => {
      dismiss();
      return true;
    });
    const offBack = registerBackHandler(() => {
      dismiss();
      return true;
    }, BACK_PRIORITY.overlay);
    document.addEventListener("pointerdown", onDown);
    return () => {
      openMenus.delete(dismiss);
      offEscape();
      offBack();
      document.removeEventListener("pointerdown", onDown);
    };
  }, [ref, open]);
}

function avoidSplitSurrogate(text: string, index: number): number {
  if (index <= 0 || index >= text.length) return index;
  const code = text.charCodeAt(index - 1);
  // 停在高代理项上时顺延一位，避免切碎 Emoji 代理对闪出替换符。
  return code >= 0xd800 && code <= 0xdbff ? index + 1 : index;
}

// 12ms 节拍：120Hz 屏限至 ~60fps，同时避免 60Hz 屏偶发 14.8ms 抖动误跳帧掉到 30fps。
const SMOOTH_MIN_FRAME_MS = 12;

/** 流式回复时按 ~60fps 节拍平滑追赶新增文本；挂载时直接展示已有内容，持续流式批次下不取消在途 rAF。 */
export function useSmoothText(target: string, live: boolean): string {
  const [shown, setShown] = useState(() => target.length);
  const shownRef = useRef(shown);
  const targetRef = useRef(target);
  const rafRef = useRef<number | null>(null);
  const lastFrameAtRef = useRef<number | null>(null);
  targetRef.current = target;
  shownRef.current = shown;

  useEffect(() => {
    if (!live) {
      if (rafRef.current !== null) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
      lastFrameAtRef.current = null;
      if (shownRef.current !== target.length) {
        shownRef.current = target.length;
        setShown(target.length);
      }
      return;
    }
    if (shownRef.current > target.length) {
      if (rafRef.current !== null) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
      lastFrameAtRef.current = null;
      shownRef.current = target.length;
      setShown(target.length);
      return;
    }
    if (shownRef.current === target.length || rafRef.current !== null) return;
    const step = (ts: number) => {
      rafRef.current = null;
      if (lastFrameAtRef.current !== null && ts - lastFrameAtRef.current < SMOOTH_MIN_FRAME_MS) {
        rafRef.current = window.requestAnimationFrame(step);
        return;
      }
      const dt =
        lastFrameAtRef.current === null
          ? 16
          : Math.min(64, Math.max(12, ts - lastFrameAtRef.current));
      lastFrameAtRef.current = ts;
      const latest = targetRef.current;
      const cur = shownRef.current;
      if (cur >= latest.length) {
        if (cur !== latest.length) {
          shownRef.current = latest.length;
          setShown(latest.length);
        }
        lastFrameAtRef.current = null;
        return;
      }
      const backlog = latest.length - cur;
      const frames = dt / 16;
      const stepChars = Math.max(Math.ceil(2 * frames), Math.ceil((backlog / 5) * frames));
      const nextRaw = Math.min(latest.length, cur + stepChars);
      const next = avoidSplitSurrogate(latest, nextRaw);
      shownRef.current = next;
      setShown(next);
      if (next < targetRef.current.length) {
        rafRef.current = window.requestAnimationFrame(step);
      } else {
        lastFrameAtRef.current = null;
      }
    };
    rafRef.current = window.requestAnimationFrame(step);
  }, [target, live]);

  useEffect(
    () => () => {
      if (rafRef.current !== null) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
      lastFrameAtRef.current = null;
    },
    [],
  );

  return live && shown < target.length
    ? target.slice(0, avoidSplitSurrogate(target, shown))
    : target;
}

/** 按下拖动条后跟随指针计算新尺寸（拖动期间直改 CSS 变量避免高频写 localStorage 与整树重绘，松手一次落盘）。 */
export function useDragSize(opts: {
  axis: "x" | "y";
  get: () => number;
  apply: (value: number) => void;
  /** 可选：松手时以最终值落盘持久化。 */
  commit?: (value: number) => void;
  /** 指针位移转换为尺寸增量的方向：1 同向，-1 反向。 */
  sign: 1 | -1;
}) {
  const stopRef = useRef<(() => void) | null>(null);
  useEffect(() => () => stopRef.current?.(), []);

  return (event: ReactPointerEvent) => {
    if (event.pointerType === "mouse" && event.button !== 0) return;
    event.preventDefault();
    stopRef.current?.();
    const target = event.currentTarget instanceof Element ? event.currentTarget : null;
    const pointerId = event.pointerId;
    try {
      target?.setPointerCapture?.(pointerId);
    } catch {
      // 忽略虚拟/不支持 capture 的指针
    }
    const start = opts.axis === "x" ? event.clientX : event.clientY;
    const base = opts.get();
    let latest = base;
    let moved = false;
    const onMove = (e: PointerEvent) => {
      const pos = opts.axis === "x" ? e.clientX : e.clientY;
      latest = base + opts.sign * (pos - start);
      moved = true;
      opts.apply(latest);
    };
    const finish = () => {
      document.removeEventListener("pointermove", onMove);
      document.removeEventListener("pointerup", finish);
      document.removeEventListener("pointercancel", finish);
      window.removeEventListener("blur", finish);
      try {
        target?.releasePointerCapture?.(pointerId);
      } catch {
        // 忽略已释放的指针
      }
      delete document.body.dataset.dragging;
      stopRef.current = null;
      if (moved) opts.commit?.(latest);
    };
    stopRef.current = finish;
    document.body.dataset.dragging = opts.axis;
    document.addEventListener("pointermove", onMove);
    document.addEventListener("pointerup", finish);
    document.addEventListener("pointercancel", finish);
    window.addEventListener("blur", finish);
  };
}
