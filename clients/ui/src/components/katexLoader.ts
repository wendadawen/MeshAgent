// KaTeX 按需懒加载器：首屏零加载 katex JS/CSS，仅在检测到数学公式时动态加载并通知订阅方轻量刷新。

import { useEffect, useSyncExternalStore } from "react";
import type { Options } from "react-markdown";

type RehypePlugin = NonNullable<Options["rehypePlugins"]>[number];

const KATEX_OPTIONS = {
  throwOnError: false,
  strict: false,
  errorColor: "inherit",
  trust: false,
  maxSize: 10,
  maxExpand: 1000,
};

let cachedPlugin: RehypePlugin | null = null;
let loadingPromise: Promise<boolean> | null = null;
const listeners = new Set<() => void>();

function notify() {
  for (const fn of [...listeners]) fn();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function isKatexLoaded(): boolean {
  return cachedPlugin !== null;
}

export function getRehypeKatexPlugin(): RehypePlugin | null {
  return cachedPlugin;
}

/** 按需动态加载 `rehype-katex` 与 `katex.min.css`（幂等去重）。 */
export function ensureKatexLoaded(): Promise<boolean> {
  if (cachedPlugin !== null) return Promise.resolve(true);
  if (loadingPromise) return loadingPromise;
  loadingPromise = Promise.all([import("rehype-katex"), import("katex/dist/katex.min.css")])
    .then(([mod]) => {
      cachedPlugin = [mod.default, KATEX_OPTIONS];
      loadingPromise = null;
      notify();
      return true;
    })
    .catch(() => {
      loadingPromise = null;
      return false;
    });
  return loadingPromise;
}

/** 仅当 `needed` 为真时触发 KaTeX 懒加载，加载完成后触发订阅组件重渲染。 */
export function useKatexReady(needed: boolean): boolean {
  const ready = useSyncExternalStore(subscribe, isKatexLoaded, isKatexLoaded);
  useEffect(() => {
    if (needed && !ready) void ensureKatexLoaded();
  }, [needed, ready]);
  return ready;
}
