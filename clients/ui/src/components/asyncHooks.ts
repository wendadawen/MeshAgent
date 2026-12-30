// 通用异步交互生命周期 Hook：挂载态守卫、单槽防重入提交锁与按键防重入提交锁。

import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type RefObject,
} from "react";
import { writeClipboardText } from "../lib/clipboard";

function isPromiseLike(value: unknown): value is PromiseLike<unknown> {
  return (
    (typeof value === "object" || typeof value === "function") &&
    value !== null &&
    "then" in value &&
    typeof (value as { then?: unknown }).then === "function"
  );
}

/** 追踪组件当前是否处于已挂载态（兼容 React StrictMode 双挂载），避免卸载后异步回写状态。 */
export function useMountedRef(): RefObject<boolean> {
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  return mountedRef;
}

/** 按根字号倍率 `--fz` 读取当前界面缩放系数（供虚拟滚动与树行高共用）。 */
export function readFontScale(fallback = 1): number {
  if (typeof document === "undefined" || typeof window === "undefined") return fallback;
  const raw = window.getComputedStyle(document.documentElement).getPropertyValue("--fz").trim();
  const parsed = Number.parseFloat(raw);
  return Number.isFinite(parsed) && parsed > 0 ? Math.min(3, Math.max(0.5, parsed)) : fallback;
}

/** 单槽防重入提交锁：支持同步/异步任务，执行期间阻止连点重入，卸载后安全释放。 */
export function useSubmitLock(onError?: (err: unknown) => void) {
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const mountedRef = useMountedRef();
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  const run = useCallback(
    (task: () => void | Promise<unknown>) => {
      if (busyRef.current) return;
      busyRef.current = true;
      setBusy(true);
      const report = (err: unknown) => {
        if (!mountedRef.current) return;
        if (onErrorRef.current) onErrorRef.current(err);
        else console.error(err);
      };
      let result: void | Promise<unknown>;
      try {
        result = task();
      } catch (err) {
        busyRef.current = false;
        if (mountedRef.current) setBusy(false);
        report(err);
        return;
      }
      if (!isPromiseLike(result)) {
        busyRef.current = false;
        if (mountedRef.current) setBusy(false);
        return;
      }
      void Promise.resolve(result)
        .catch(report)
        .finally(() => {
          busyRef.current = false;
          if (mountedRef.current) setBusy(false);
        });
    },
    [mountedRef],
  );

  return { busy, busyRef, mountedRef, run };
}

/** 按键防重入提交锁：用于列表多项独立并发操作，追踪进行中的键集合，支持 reset 失效旧代并在卸载后安全丢弃更新。 */
export function useKeyedLock(onError?: (err: unknown) => void) {
  const [busyKeys, setBusyKeys] = useState<ReadonlySet<string>>(() => new Set());
  const busyRef = useRef<Set<string>>(new Set());
  const genRef = useRef(0);
  const mountedRef = useMountedRef();
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  const reset = useCallback(() => {
    genRef.current += 1;
    if (busyRef.current.size > 0) {
      busyRef.current.clear();
      if (mountedRef.current) setBusyKeys(new Set());
    }
  }, [mountedRef]);

  const run = useCallback(
    (key: string, task: () => void | Promise<unknown>) => {
      if (busyRef.current.has(key)) return;
      const gen = genRef.current;
      busyRef.current.add(key);
      setBusyKeys(new Set(busyRef.current));
      const release = () => {
        if (genRef.current !== gen) return;
        busyRef.current.delete(key);
        if (mountedRef.current) setBusyKeys(new Set(busyRef.current));
      };
      const report = (err: unknown) => {
        if (!mountedRef.current || genRef.current !== gen) return;
        if (onErrorRef.current) onErrorRef.current(err);
        else console.error(err);
      };
      let result: void | Promise<unknown>;
      try {
        result = task();
      } catch (err) {
        release();
        report(err);
        return;
      }
      if (!isPromiseLike(result)) {
        release();
        return;
      }
      void Promise.resolve(result).catch(report).finally(release);
    },
    [mountedRef],
  );

  return { busyKeys, run, reset };
}

/** 统一的复制 + 1600ms 成功回执 Hook（带单调序号守卫防乱序覆写，自动清理定时器与卸载态）。 */
export function useCopyFeedback(onCopy?: (text: string) => Promise<boolean>) {
  const [copied, setCopied] = useState(false);
  const timerRef = useRef(0);
  const seqRef = useRef(0);
  const mountedRef = useMountedRef();

  useEffect(() => {
    return () => {
      window.clearTimeout(timerRef.current);
    };
  }, []);

  const copy = useCallback(
    (text: string) => {
      if (!text) return;
      const mySeq = (seqRef.current += 1);
      window.clearTimeout(timerRef.current);
      setCopied(false);
      const task: Promise<boolean> = onCopy ? onCopy(text) : writeClipboardText(text);
      void task.then(
        (ok) => {
          if (!mountedRef.current || seqRef.current !== mySeq) return;
          if (!ok) {
            setCopied(false);
            return;
          }
          setCopied(true);
          window.clearTimeout(timerRef.current);
          timerRef.current = window.setTimeout(() => {
            if (mountedRef.current && seqRef.current === mySeq) setCopied(false);
          }, 1600);
        },
        () => {
          if (mountedRef.current && seqRef.current === mySeq) setCopied(false);
        },
      );
    },
    [onCopy, mountedRef],
  );

  return { copied, copy };
}

export interface SlotGuard<K extends string = string> {
  /** 开启槽位新一轮请求并返回实时判活函数；卸载或同槽位再次 begin/invalidate 后立即失效。 */
  begin: (slot: K) => () => boolean;
  /** 仅使指定槽位在途请求失效。 */
  invalidate: (slot: K) => void;
  /** 使全部槽位在途请求失效。 */
  invalidateAll: () => void;
  /** 当前组件是否仍处于已挂载态。 */
  isMounted: () => boolean;
}

/** 分槽位异步防竞态守卫：替代组件内手工维护 seqRef / mountedRef。 */
export function useSlotGuard<K extends string = string>(): SlotGuard<K> {
  const mountedRef = useMountedRef();
  const seqCounterRef = useRef(0);
  const seqsRef = useRef<Map<K, number>>(new Map());

  useEffect(() => {
    const seqs = seqsRef.current;
    return () => {
      seqs.clear();
    };
  }, []);

  return useMemo(
    () => ({
      begin: (slot: K) => {
        const next = (seqCounterRef.current += 1);
        seqsRef.current.set(slot, next);
        return () => mountedRef.current && seqsRef.current.get(slot) === next;
      },
      invalidate: (slot: K) => {
        seqsRef.current.delete(slot);
      },
      invalidateAll: () => {
        seqsRef.current.clear();
      },
      isMounted: () => mountedRef.current,
    }),
    [mountedRef],
  );
}

/** 统一封装 ResizeObserver（兼容无 ResizeObserver 的测试环境，可选防抖），返回取消监听函数。 */
export function observeElementResize(
  el: Element | null,
  onResize: (entries: ResizeObserverEntry[]) => void,
  debounceMs = 0,
): () => void {
  if (!el || typeof ResizeObserver === "undefined") return () => undefined;
  let timer = 0;
  const observer = new ResizeObserver((entries) => {
    if (debounceMs > 0) {
      window.clearTimeout(timer);
      timer = window.setTimeout(() => onResize(entries), debounceMs);
    } else {
      onResize(entries);
    }
  });
  observer.observe(el);
  return () => {
    if (timer) window.clearTimeout(timer);
    observer.disconnect();
  };
}

/** 实时监听容器元素宽度（px），供工作台双栏与宽屏对照 Diff 共用。 */
export function useElementWidth(ref: RefObject<HTMLElement | null>): number {
  const [width, setWidth] = useState(0);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const sync = () => {
      const rectW = el.getBoundingClientRect().width;
      const next = Math.round(rectW > 0 ? rectW : el.clientWidth);
      setWidth((prev) => (Math.abs(prev - next) >= 1 ? next : prev));
    };
    sync();
    return observeElementResize(el, (entries) => {
      const w = entries[0]?.contentRect.width;
      if (typeof w === "number" && Number.isFinite(w) && w > 0) {
        const next = Math.round(w);
        setWidth((prev) => (Math.abs(prev - next) >= 1 ? next : prev));
      } else {
        sync();
      }
    });
  }, [ref]);
  return width;
}

type DocumentTheme = "light" | "dark";

const themeListeners = new Set<() => void>();
let themeObserver: MutationObserver | null = null;

function readDocumentTheme(): DocumentTheme {
  if (typeof document === "undefined") return "light";
  return document.documentElement.dataset.theme === "dark" ? "dark" : "light";
}

function subscribeDocumentTheme(listener: () => void): () => void {
  themeListeners.add(listener);
  if (
    !themeObserver &&
    typeof document !== "undefined" &&
    typeof MutationObserver !== "undefined"
  ) {
    themeObserver = new MutationObserver(() => {
      for (const fn of themeListeners) fn();
    });
    themeObserver.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-theme"],
    });
  }
  return () => {
    themeListeners.delete(listener);
    if (themeListeners.size === 0 && themeObserver) {
      themeObserver.disconnect();
      themeObserver = null;
    }
  };
}

/** 单例订阅根节点的 data-theme 属性，供 Mermaid 与 HTML 预览共用。 */
export function useDocumentTheme(): DocumentTheme {
  return useSyncExternalStore(subscribeDocumentTheme, readDocumentTheme, () => "light");
}

const fontScaleListeners = new Set<() => void>();
let fontScaleObserver: MutationObserver | null = null;
let cachedFontScale: number | null = null;

function getFontScaleSnapshot(): number {
  if (cachedFontScale === null) cachedFontScale = readFontScale();
  return cachedFontScale;
}

function subscribeFontScale(listener: () => void): () => void {
  fontScaleListeners.add(listener);
  if (
    !fontScaleObserver &&
    typeof document !== "undefined" &&
    typeof MutationObserver !== "undefined"
  ) {
    cachedFontScale = readFontScale();
    fontScaleObserver = new MutationObserver(() => {
      const next = readFontScale();
      if (next === cachedFontScale) return;
      cachedFontScale = next;
      for (const fn of fontScaleListeners) fn();
    });
    fontScaleObserver.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["style"],
    });
  }
  return () => {
    fontScaleListeners.delete(listener);
    if (fontScaleListeners.size === 0 && fontScaleObserver) {
      fontScaleObserver.disconnect();
      fontScaleObserver = null;
      cachedFontScale = null;
    }
  };
}

/** 单例订阅根节点 `--fz` 字号倍率，避免每份 Diff 各自挂载 MutationObserver。 */
export function useFontScale(): number {
  return useSyncExternalStore(subscribeFontScale, getFontScaleSnapshot, () => 1);
}

function findNearestScrollContainer(el: HTMLElement): HTMLElement | null {
  let cur: HTMLElement | null = el.parentElement;
  while (cur) {
    const oy = window.getComputedStyle(cur).overflowY;
    if (oy === "auto" || oy === "scroll" || oy === "overlay") return cur;
    cur = cur.parentElement;
  }
  return null;
}

/** 距底自动加载 Hook：滚动接近底部或哨兵进入视口时自动续载（仅容器实际溢出可滚时触发，杜绝空容器与测试环境误触发）。 */
export function useAutoLoadOnScroll(opts: {
  enabled: boolean;
  sentinelRef: RefObject<HTMLElement | null>;
  scrollerRef?: RefObject<HTMLElement | null>;
  resolveScroller?: () => HTMLElement | Window | null;
  thresholdPx?: number;
  triggerKey?: string | number;
  onLoadMore: () => void;
}) {
  const {
    enabled,
    sentinelRef,
    scrollerRef,
    resolveScroller,
    thresholdPx = 200,
    triggerKey,
    onLoadMore,
  } = opts;
  const loadRef = useRef(onLoadMore);
  loadRef.current = onLoadMore;
  const resolveRef = useRef(resolveScroller);
  resolveRef.current = resolveScroller;

  useEffect(() => {
    if (!enabled) return;
    const sentinel = sentinelRef.current;
    if (!sentinel) return;
    const target: HTMLElement | Window | null =
      scrollerRef?.current ?? resolveRef.current?.() ?? findNearestScrollContainer(sentinel);
    if (!target) return;
    const targetEl = target instanceof HTMLElement ? target : null;

    let fired = false;
    const trigger = () => {
      if (fired) return;
      fired = true;
      loadRef.current();
    };

    const canScroll = () =>
      targetEl
        ? targetEl.scrollHeight - targetEl.clientHeight > 2
        : document.documentElement.scrollHeight - window.innerHeight > 2;

    const isNearBottom = () => {
      if (!canScroll()) return false;
      if (targetEl) {
        return targetEl.scrollTop + targetEl.clientHeight >= targetEl.scrollHeight - thresholdPx;
      }
      return (
        window.scrollY + window.innerHeight >= document.documentElement.scrollHeight - thresholdPx
      );
    };

    const onScroll = () => {
      if (isNearBottom()) trigger();
    };

    target.addEventListener("scroll", onScroll, { passive: true });
    let observer: IntersectionObserver | null = null;
    if (typeof IntersectionObserver !== "undefined") {
      observer = new IntersectionObserver(
        (entries) => {
          if (entries.some((e) => e.isIntersecting) && canScroll()) trigger();
        },
        {
          root: targetEl,
          rootMargin: `0px 0px ${thresholdPx}px 0px`,
        },
      );
      observer.observe(sentinel);
    }

    if (isNearBottom()) trigger();

    return () => {
      target.removeEventListener("scroll", onScroll);
      observer?.disconnect();
    };
  }, [enabled, sentinelRef, scrollerRef, thresholdPx, triggerKey]);
}
