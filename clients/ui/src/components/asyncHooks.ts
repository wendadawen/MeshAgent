// 通用异步交互生命周期 Hook：挂载态守卫、单槽防重入提交锁与按键防重入提交锁。

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type RefObject,
} from "react";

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
      let result: void | Promise<unknown>;
      try {
        result = task();
      } catch (err) {
        busyRef.current = false;
        if (mountedRef.current) setBusy(false);
        onErrorRef.current?.(err);
        return;
      }
      if (!isPromiseLike(result)) {
        busyRef.current = false;
        if (mountedRef.current) setBusy(false);
        return;
      }
      void Promise.resolve(result)
        .catch((err) => {
          onErrorRef.current?.(err);
        })
        .finally(() => {
          busyRef.current = false;
          if (mountedRef.current) setBusy(false);
        });
    },
    [mountedRef],
  );

  return { busy, busyRef, mountedRef, run };
}

/** 按键防重入提交锁：用于列表多项独立并发操作，追踪进行中的键集合并在卸载后安全丢弃更新。 */
export function useKeyedLock(onError?: (err: unknown) => void) {
  const [busyKeys, setBusyKeys] = useState<ReadonlySet<string>>(() => new Set());
  const busyRef = useRef<Set<string>>(new Set());
  const mountedRef = useMountedRef();
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;

  const run = useCallback(
    (key: string, task: () => Promise<unknown>) => {
      if (busyRef.current.has(key)) return;
      busyRef.current.add(key);
      setBusyKeys(new Set(busyRef.current));
      void task()
        .catch((err) => {
          onErrorRef.current?.(err);
        })
        .finally(() => {
          busyRef.current.delete(key);
          if (mountedRef.current) setBusyKeys(new Set(busyRef.current));
        });
    },
    [mountedRef],
  );

  return { busyKeys, run };
}

/** 受限 WebView 下无 Clipboard API 时的隐藏 textarea 复制回退。 */
function copyViaTextarea(text: string): boolean {
  if (typeof document === "undefined") return false;
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.opacity = "0";
  area.style.pointerEvents = "none";
  document.body.appendChild(area);
  try {
    area.focus({ preventScroll: true });
    area.select();
    area.setSelectionRange(0, area.value.length);
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    area.remove();
  }
}

/** 统一的复制 + 1600ms 成功回执 Hook（供代码块、Mermaid 与 ToolCard 共用，自动清理定时器与卸载态）。 */
export function useCopyFeedback(onCopy?: (text: string) => Promise<boolean>) {
  const [copied, setCopied] = useState(false);
  const timerRef = useRef(0);
  const mountedRef = useMountedRef();

  useEffect(() => {
    return () => {
      window.clearTimeout(timerRef.current);
    };
  }, []);

  const copy = useCallback(
    (text: string) => {
      if (!text) return;
      const task: Promise<boolean> = onCopy
        ? onCopy(text)
        : navigator.clipboard?.writeText
          ? navigator.clipboard.writeText(text).then(
              () => true,
              () => copyViaTextarea(text),
            )
          : Promise.resolve(copyViaTextarea(text));
      void task.then(
        (ok) => {
          if (!ok || !mountedRef.current) return;
          setCopied(true);
          window.clearTimeout(timerRef.current);
          timerRef.current = window.setTimeout(() => {
            if (mountedRef.current) setCopied(false);
          }, 1600);
        },
        () => undefined,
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
        const next = (seqsRef.current.get(slot) ?? 0) + 1;
        seqsRef.current.set(slot, next);
        return () => mountedRef.current && seqsRef.current.get(slot) === next;
      },
      invalidate: (slot: K) => {
        seqsRef.current.set(slot, (seqsRef.current.get(slot) ?? 0) + 1);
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

export type DocumentTheme = "light" | "dark";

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

/** 单例订阅根节点的 data-theme 属性，供 Mermaid / HTML 预览 / Canvas 共用。 */
export function useDocumentTheme(): DocumentTheme {
  return useSyncExternalStore(subscribeDocumentTheme, readDocumentTheme, () => "light");
}
