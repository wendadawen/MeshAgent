// 通用异步交互生命周期 Hook：挂载态守卫、单槽防重入提交锁与按键防重入提交锁。

import { useCallback, useEffect, useRef, useState, type RefObject } from "react";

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

/** 单槽防重入提交锁：支持同步/异步任务，执行期间阻止连点重入，卸载后安全释放。 */
export function useSubmitLock() {
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const mountedRef = useMountedRef();

  const run = useCallback(
    (task: () => void | Promise<unknown>) => {
      if (busyRef.current) return;
      busyRef.current = true;
      setBusy(true);
      let result: void | Promise<unknown>;
      try {
        result = task();
      } catch {
        busyRef.current = false;
        if (mountedRef.current) setBusy(false);
        return;
      }
      if (!isPromiseLike(result)) {
        busyRef.current = false;
        if (mountedRef.current) setBusy(false);
        return;
      }
      void Promise.resolve(result)
        .catch(() => undefined)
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
export function useKeyedLock() {
  const [busyKeys, setBusyKeys] = useState<ReadonlySet<string>>(() => new Set());
  const busyRef = useRef<Set<string>>(new Set());
  const mountedRef = useMountedRef();

  const run = useCallback(
    (key: string, task: () => Promise<unknown>) => {
      if (busyRef.current.has(key)) return;
      busyRef.current.add(key);
      setBusyKeys(new Set(busyRef.current));
      void task()
        .catch(() => undefined)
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
  try {
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.opacity = "0";
    area.style.pointerEvents = "none";
    document.body.appendChild(area);
    area.focus();
    area.select();
    const ok = document.execCommand("copy");
    area.remove();
    return ok;
  } catch {
    return false;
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
