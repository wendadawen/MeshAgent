// 对话滚动控制器：统一管理贴底锚点、软键盘视口缩放、向前翻页位置补偿与新消息胶囊提示。
//
// 核心不变量：
// 1. 贴底状态仅由用户真实滚动改变，软键盘升降或旋转导致的视口高度变化绝不改写贴底意图；
// 2. 顶部插入更早历史只改变 firstSeq，同步按高度增量补偿 scrollTop，绝不误触发「新消息」；
// 3. 只有尾部 lastSeq 增长且用户不在底部时，才点亮「新消息」胶囊。

import { useEffect, useLayoutEffect, useRef, useState } from "react";

const NEAR_BOTTOM = 90;
const SHOW_JUMP = 400;
const TOP_LOAD_THRESHOLD = 180;

export interface TopLoadOptions {
  hasMore: boolean;
  loadingMore: boolean;
  onLoadEarlier: () => void;
}

export function useChatScroll(firstSeq: number | null, lastSeq: number, topLoad?: TopLoadOptions) {
  const scroll = useRef<HTMLDivElement>(null);
  const flow = useRef<HTMLDivElement>(null);
  const dock = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const jumping = useRef(false);
  const jumpTimer = useRef(0);
  const lastClientH = useRef(0);
  const lastScrollH = useRef(0);
  const prevFirstSeq = useRef<number | null>(firstSeq);
  const prevLastSeq = useRef(lastSeq);
  const topLoadRef = useRef<TopLoadOptions | undefined>(topLoad);
  topLoadRef.current = topLoad;
  const [away, setAway] = useState(false);
  const [fresh, setFresh] = useState(false);

  // 向前翻页插入更早历史时，按 scrollHeight 增量同步补偿 scrollTop，保持当前阅读位置纹丝不动。
  useLayoutEffect(() => {
    const el = scroll.current;
    const prev = prevFirstSeq.current;
    prevFirstSeq.current = firstSeq;
    if (!el) return;
    if (firstSeq !== null && prev !== null && firstSeq < prev && lastScrollH.current > 0) {
      const delta = el.scrollHeight - lastScrollH.current;
      if (delta > 0) el.scrollTop += delta;
    }
    lastScrollH.current = el.scrollHeight;
  }, [firstSeq]);

  // 若当前已加载内容不足一屏且仍有更早历史（无法触发上滑滚动），自动补拉一页铺满视口。
  useEffect(() => {
    const el = scroll.current;
    if (!el || firstSeq === null || !topLoad?.hasMore || topLoad.loadingMore) return;
    if (el.clientHeight > 0 && el.scrollHeight <= el.clientHeight + 40) {
      topLoad.onLoadEarlier();
    }
  }, [firstSeq, topLoad?.hasMore, topLoad?.loadingMore, topLoad?.onLoadEarlier]);

  // 仅当尾部事件序号真正增长且用户不在底部时，才提示「新消息」；清屏复位时收起胶囊。
  useEffect(() => {
    const prev = prevLastSeq.current;
    prevLastSeq.current = lastSeq;
    if (lastSeq === 0) {
      stick.current = true;
      jumping.current = false;
      setAway(false);
      setFresh(false);
      return;
    }
    if (prev > 0 && lastSeq > prev && !stick.current) {
      setAway(true);
      setFresh(true);
    }
  }, [lastSeq]);

  useEffect(() => {
    const el = scroll.current;
    if (el) {
      lastClientH.current = el.clientHeight;
      lastScrollH.current = el.scrollHeight;
    }
    if (typeof ResizeObserver === "undefined") return;
    const pinIfSticky = () => {
      const box = scroll.current;
      if (!box) return;
      if (stick.current) box.scrollTop = box.scrollHeight;
      lastScrollH.current = box.scrollHeight;
    };
    const onContent = new ResizeObserver(pinIfSticky);
    const onViewport = new ResizeObserver(() => {
      const box = scroll.current;
      if (!box) return;
      lastClientH.current = box.clientHeight;
      if (stick.current) box.scrollTop = box.scrollHeight;
      lastScrollH.current = box.scrollHeight;
    });
    if (flow.current) onContent.observe(flow.current);
    if (dock.current) onContent.observe(dock.current);
    if (el) onViewport.observe(el);
    const cancelJump = () => {
      if (!jumping.current) return;
      jumping.current = false;
      window.clearTimeout(jumpTimer.current);
      jumpTimer.current = 0;
    };
    el?.addEventListener("wheel", cancelJump, { passive: true });
    el?.addEventListener("touchstart", cancelJump, { passive: true });
    return () => {
      window.clearTimeout(jumpTimer.current);
      el?.removeEventListener("wheel", cancelJump);
      el?.removeEventListener("touchstart", cancelJump);
      onContent.disconnect();
      onViewport.disconnect();
    };
  }, []);

  const onScroll = () => {
    const el = scroll.current;
    if (!el) return;
    if (el.clientHeight !== lastClientH.current) {
      lastClientH.current = el.clientHeight;
      if (stick.current) el.scrollTop = el.scrollHeight;
      return;
    }
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (jumping.current) {
      if (dist < NEAR_BOTTOM) jumping.current = false;
      return;
    }
    stick.current = dist < NEAR_BOTTOM;
    if (stick.current) {
      setAway(false);
      setFresh(false);
    } else if (dist > SHOW_JUMP) {
      setAway(true);
    }
    const loader = topLoadRef.current;
    if (
      loader?.hasMore &&
      !loader.loadingMore &&
      !stick.current &&
      el.scrollTop <= TOP_LOAD_THRESHOLD
    ) {
      loader.onLoadEarlier();
    }
  };

  const jump = () => {
    stick.current = true;
    jumping.current = true;
    window.clearTimeout(jumpTimer.current);
    jumpTimer.current = window.setTimeout(() => {
      jumping.current = false;
      jumpTimer.current = 0;
    }, 900);
    setAway(false);
    setFresh(false);
    scroll.current?.scrollTo({ top: scroll.current.scrollHeight, behavior: "smooth" });
  };

  return { scroll, flow, dock, away, fresh, onScroll, jump };
}
