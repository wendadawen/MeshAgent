// 自适应 60/120fps 平滑流式吐字 Hook：持续动画环不受新分片到达打断，历史消息零动画直出。

import { useEffect, useRef, useState } from "react";

export interface SmoothTextResult {
  text: string;
  animating: boolean;
}

export function useSmoothText(target: string, live: boolean): SmoothTextResult {
  // 只有实际经历过 live 的条目才做平滑追赶，历史加载条目直接完整展示。
  const trackRef = useRef(live);
  if (live) trackRef.current = true;

  const [shown, setShown] = useState<number>(() => (live ? 0 : target.length));
  const shownRef = useRef(shown);
  const targetRef = useRef(target);
  const liveRef = useRef(live);
  const rafRef = useRef(0);
  const lastTsRef = useRef(0);
  const carryRef = useRef(0);

  targetRef.current = target;
  liveRef.current = live;

  useEffect(() => {
    return () => {
      if (rafRef.current) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = 0;
      }
    };
  }, []);

  useEffect(() => {
    if (!trackRef.current) {
      if (shownRef.current !== target.length) {
        shownRef.current = target.length;
        setShown(target.length);
      }
      return;
    }
    if (target.length < shownRef.current) {
      shownRef.current = target.length;
      carryRef.current = 0;
      setShown(target.length);
      return;
    }
    if (shownRef.current >= target.length || rafRef.current !== 0) return;

    lastTsRef.current = 0;
    const tick = (ts: number) => {
      const full = targetRef.current;
      const cur = shownRef.current;
      if (cur >= full.length) {
        rafRef.current = 0;
        carryRef.current = 0;
        return;
      }

      const dt = lastTsRef.current > 0 ? Math.min(48, Math.max(4, ts - lastTsRef.current)) : 16.67;
      lastTsRef.current = ts;
      const frames = dt / 16.67;
      const backlog = full.length - cur;
      // 在线时按积压量自适应吐字，收尾时平稳加速完成而不生硬跳变。
      const charsPerFrame = liveRef.current
        ? Math.max(1.2, backlog / 10)
        : Math.max(3, backlog / 6);

      carryRef.current += charsPerFrame * frames;
      const advance = Math.floor(carryRef.current);
      if (advance > 0) {
        carryRef.current -= advance;
        const next = safeSliceEnd(full, Math.min(full.length, cur + advance));
        shownRef.current = next;
        setShown(next);
        if (next >= full.length) {
          rafRef.current = 0;
          carryRef.current = 0;
          return;
        }
      }
      rafRef.current = window.requestAnimationFrame(tick);
    };

    rafRef.current = window.requestAnimationFrame(tick);
  }, [target, live]);

  if (!trackRef.current || shown >= target.length) {
    return { text: target, animating: false };
  }
  return { text: target.slice(0, shown), animating: true };
}

function safeSliceEnd(text: string, index: number): number {
  if (index <= 0 || index >= text.length) return index;
  const code = text.charCodeAt(index - 1);
  // 避免截断 UTF-16 代理对导致 emoji 闪烁乱码。
  if (code >= 0xd800 && code <= 0xdbff) return Math.min(text.length, index + 1);
  return index;
}
