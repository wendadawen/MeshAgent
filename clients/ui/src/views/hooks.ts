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
import { useMountedRef, useSlotGuard, type SlotGuard } from "../components/asyncHooks";
import { registerEscapeHandler, suppressNextClick } from "../components/overlays";
import { BACK_PRIORITY, registerBackHandler } from "../state/back";
import { currentHubEpoch, isHubEpoch } from "../state/connection";
import { reportError } from "../state/errors";
import { NARROW_MEDIA_QUERY } from "../lib/format";
import { useMesh } from "../state/store";

export const clamp = (value: number, min: number, max: number) =>
  Math.max(min, Math.min(max, value));

/** 绑定当前 Hub 代际（及可选 hubId）的分槽位防竞态守卫，切 Hub 或全量失效后在途回包自动失效。 */
export function useHubSlotGuard<K extends string = string>(hubId?: string | null): SlotGuard<K> {
  const base = useSlotGuard<K>();
  const hubRef = useRef(hubId);
  hubRef.current = hubId;
  const genRef = useRef(0);
  return useMemo(
    () => ({
      ...base,
      begin: (slot: K) => {
        const isCurrent = base.begin(slot);
        const gen = genRef.current;
        const epoch = currentHubEpoch();
        const pinnedHub = hubRef.current;
        return () =>
          genRef.current === gen &&
          isCurrent() &&
          isHubEpoch(epoch) &&
          (pinnedHub === undefined || useMesh.getState().hubId === pinnedHub);
      },
      invalidateAll: () => {
        genRef.current += 1;
        base.invalidateAll();
      },
    }),
    [base],
  );
}

interface HubActionLock<K extends string = string> {
  /** 当前持锁动作键（空闲为 null）。 */
  busyKey: K | null;
  /** 是否存在进行中的动作。 */
  busy: boolean;
  /** 实时持锁键 Ref（供同步重入判断）。 */
  busyKeyRef: RefObject<K | null>;
  /** 串行执行异步动作：单调 seq 防被动重连旧回包解新锁，默认由 hubEpoch 守卫业务回调不串写表单。 */
  run: <T>(
    key: K,
    task: () => Promise<T>,
    onDone?: (res: T) => void,
    opts?: { guardEpoch?: boolean },
  ) => Promise<void>;
  /** 递增序号并立刻清空当前锁状态（切 Hub 或连接重置时调用）。 */
  reset: () => void;
}

/** 单槽异步防重入与代际守卫锁：兼顾被动重连（不递增 hubEpoch）隔离与同 Hub 主动重连不死锁按钮。 */
export function useHubActionLock<K extends string = string>(
  onError: (err: unknown) => void = reportError,
): HubActionLock<K> {
  const [busyKey, setBusyKey] = useState<K | null>(null);
  const busyKeyRef = useRef<K | null>(null);
  const seqRef = useRef(0);
  const mountedRef = useMountedRef();
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  useEffect(
    () => () => {
      seqRef.current += 1;
      busyKeyRef.current = null;
    },
    [],
  );

  const reset = useCallback(() => {
    seqRef.current += 1;
    busyKeyRef.current = null;
    setBusyKey(null);
  }, []);

  const run = useCallback(
    async <T>(
      key: K,
      task: () => Promise<T>,
      onDone?: (res: T) => void,
      opts?: { guardEpoch?: boolean },
    ) => {
      if (busyKeyRef.current !== null) return;
      const seq = (seqRef.current += 1);
      const epoch = currentHubEpoch();
      busyKeyRef.current = key;
      setBusyKey(key);
      try {
        const res = await task();
        const epochOk = opts?.guardEpoch === false || isHubEpoch(epoch);
        if (mountedRef.current && seqRef.current === seq && epochOk) {
          onDone?.(res);
        }
      } catch (err) {
        const epochOk = opts?.guardEpoch === false || isHubEpoch(epoch);
        if (mountedRef.current && seqRef.current === seq && epochOk) {
          onErrorRef.current(err);
        }
      } finally {
        if (seqRef.current === seq && busyKeyRef.current === key) {
          busyKeyRef.current = null;
          if (mountedRef.current) setBusyKey(null);
        }
      }
    },
    [mountedRef],
  );

  return useMemo(
    () => ({ busyKey, busy: busyKey !== null, busyKeyRef, run, reset }),
    [busyKey, run, reset],
  );
}

interface SharedClock {
  now: number;
  timer: number | null;
  listeners: Set<() => void>;
}

const clocks = new Map<number, SharedClock>();
let clocksVisListening = false;

function stopClockTimer(clock: SharedClock) {
  if (clock.timer !== null) {
    window.clearInterval(clock.timer);
    clock.timer = null;
  }
}

function startClockTimer(ms: number, clock: SharedClock) {
  if (clock.timer !== null || (typeof document !== "undefined" && document.hidden)) return;
  clock.timer = window.setInterval(() => {
    clock.now = Date.now();
    clock.listeners.forEach((fn) => fn());
  }, ms);
}

function onClocksVisibilityChange() {
  const hidden = typeof document !== "undefined" && document.hidden;
  const now = hidden ? 0 : Date.now();
  clocks.forEach((clock, ms) => {
    if (hidden) return stopClockTimer(clock);
    clock.now = now;
    clock.listeners.forEach((fn) => fn());
    startClockTimer(ms, clock);
  });
}

function getSharedClock(ms: number): SharedClock {
  let entry = clocks.get(ms);
  if (!entry) {
    entry = { now: Date.now(), timer: null, listeners: new Set() };
    clocks.set(ms, entry);
  }
  return entry;
}

const noopSubscribe = () => () => undefined;

/** 共享单例时钟：相同刷新周期复用定时器，后台隐藏自动暂停，回前台即时追平；`ms = null` 时冻结在最近时刻。 */
export function useNow(ms: number | null): number {
  const lastNow = useRef(Date.now());
  const subscribe = useCallback(
    (onStoreChange: () => void) => {
      if (ms === null || ms <= 0) return noopSubscribe();
      const clock = getSharedClock(ms);
      if (clock.listeners.size === 0) clock.now = Date.now();
      clock.listeners.add(onStoreChange);
      startClockTimer(ms, clock);
      if (!clocksVisListening && typeof document !== "undefined") {
        document.addEventListener("visibilitychange", onClocksVisibilityChange);
        clocksVisListening = true;
      }
      return () => {
        clock.listeners.delete(onStoreChange);
        if (clock.listeners.size === 0) {
          stopClockTimer(clock);
          clocks.delete(ms);
          if (clocks.size === 0 && clocksVisListening && typeof document !== "undefined") {
            document.removeEventListener("visibilitychange", onClocksVisibilityChange);
            clocksVisListening = false;
          }
        }
      };
    },
    [ms],
  );
  // 渲染期快照保持纯只读，不向模块级 clocks 写入条目，避免并发中断渲染或 SSR 泄漏空时钟。
  const getSnapshot = useCallback(() => {
    if (ms === null || ms <= 0) return lastNow.current;
    return clocks.get(ms)?.now ?? lastNow.current;
  }, [ms]);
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
      if (typeof document !== "undefined" && document.hidden) return;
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
      if (typeof document !== "undefined" && document.hidden) clear();
      else refresh();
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
const claimedPopovers = new Set<Element>();

function dismissUnclaimedMenus() {
  if (typeof document === "undefined") return;
  for (const el of document.querySelectorAll('[data-mesh-popover][role="menu"]')) {
    if (claimedPopovers.has(el)) continue;
    const ev =
      typeof PointerEvent === "function"
        ? new PointerEvent("pointerdown", { bubbles: true, pointerType: "mouse" })
        : new Event("pointerdown", { bubbles: true });
    document.documentElement.dispatchEvent(ev);
    return;
  }
}

export function useModalBack(onClose: () => void, open = true) {
  const close = useRef(onClose);
  close.current = onClose;
  useLayoutEffect(() => {
    if (!open) return;
    for (const dismiss of openMenus) dismiss();
    dismissUnclaimedMenus();
  }, [open]);
  useEffect(() => {
    if (!open) return;
    return registerBackHandler(() => {
      close.current();
      return true;
    }, BACK_PRIORITY.modal);
  }, [open]);
}

/** 点击 ref/所属弹层之外的区域或触发返回键时关闭（捕获阶段监听防外部 stopPropagation 吞事件）。 */
export function useDismiss(
  ref: RefObject<HTMLElement | null>,
  open: boolean,
  onClose: () => void,
  contentRef?: RefObject<HTMLElement | null>,
) {
  // 回调更新不应重新入栈，避免背景弹层因重绘跳到前面。
  const close = useRef(onClose);
  close.current = onClose;
  const wasOpenRef = useRef(false);
  const preOpenPopoversRef = useRef<Set<Element>>(new Set());
  const ownedPopoversRef = useRef<Set<Element>>(new Set());
  if (open && !wasOpenRef.current) {
    preOpenPopoversRef.current =
      typeof document !== "undefined"
        ? new Set(document.querySelectorAll("[data-mesh-popover]"))
        : new Set();
  }
  wasOpenRef.current = open;
  useLayoutEffect(() => {
    if (!open || contentRef) return;
    const owned = new Set<Element>();
    for (const el of document.querySelectorAll("[data-mesh-popover]")) {
      if (!preOpenPopoversRef.current.has(el) && !claimedPopovers.has(el)) {
        owned.add(el);
        claimedPopovers.add(el);
      }
    }
    ownedPopoversRef.current = owned;
    return () => {
      for (const el of owned) claimedPopovers.delete(el);
      ownedPopoversRef.current = new Set();
    };
  }, [open, contentRef]);
  useEffect(() => {
    if (!open) return;
    const dismiss = () => close.current();
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (!target) return;
      if (ref.current?.contains(target) || contentRef?.current?.contains(target)) return;
      for (const pop of ownedPopoversRef.current) {
        if (pop.contains(target)) return;
      }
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
    document.addEventListener("pointerdown", onDown, true);
    return () => {
      openMenus.delete(dismiss);
      offEscape();
      offBack();
      document.removeEventListener("pointerdown", onDown, true);
    };
  }, [ref, open, contentRef]);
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
  const releaseRafRef = useRef<number | null>(null);
  useEffect(
    () => () => {
      const owned = stopRef.current !== null || releaseRafRef.current !== null;
      if (releaseRafRef.current !== null) {
        window.cancelAnimationFrame(releaseRafRef.current);
        releaseRafRef.current = null;
      }
      stopRef.current?.();
      if (owned) delete document.body.dataset.dragging;
    },
    [],
  );

  return (event: ReactPointerEvent) => {
    if (event.pointerType === "mouse" && event.button !== 0) return;
    event.preventDefault();
    if (releaseRafRef.current !== null) {
      window.cancelAnimationFrame(releaseRafRef.current);
      releaseRafRef.current = null;
    }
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
      if (e.pointerId !== pointerId) return;
      const pos = opts.axis === "x" ? e.clientX : e.clientY;
      latest = base + opts.sign * (pos - start);
      moved = true;
      opts.apply(latest);
    };
    const cleanup = (deferClearDragging: boolean) => {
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
      if (moved) opts.commit?.(latest);
      if (deferClearDragging) {
        // 延后一帧移除 data-dragging，让同步落盘的 :root CSS 变量先生效再恢复过渡动画。
        releaseRafRef.current = window.requestAnimationFrame(() => {
          releaseRafRef.current = null;
          delete document.body.dataset.dragging;
        });
      } else {
        delete document.body.dataset.dragging;
      }
    };
    const onUp = (e: PointerEvent) => {
      if (e.pointerId !== pointerId) return;
      cleanup(true);
    };
    const onBlur = () => cleanup(true);
    stopRef.current = () => cleanup(false);
    document.body.dataset.dragging = opts.axis;
    document.addEventListener("pointermove", onMove);
    document.addEventListener("pointerup", onUp);
    document.addEventListener("pointercancel", onUp);
    window.addEventListener("blur", onBlur);
  };
}
