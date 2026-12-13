// 对话滚动控制器：统一管理贴底锚点、软键盘视口缩放、向前翻页 DOM 节点锚点补偿与新消息胶囊提示。
//
// 核心不变量：
// 1. `.scroll` 关闭 `overflow-anchor: none`，`.flow` 建立 `position: relative` 独立坐标系，避免原生锚点双倍回弹与 offsetParent 逃逸；
// 2. 向前翻页前记录可视锚点节点的 `offsetTop`（单条目跨页缝合时同时记录底边），精确区分「命中锚点位移为 0」与「锚点缺失」；
// 3. 自动补拉阈值严格大于 `NEAR_BOTTOM`，彻底消除 `(clientHeight + 40, clientHeight + 90)` 永久翻页死区；
// 4. 仅当尾部 `lastSeq` 增长且用户不在底部时点亮「新消息」胶囊。

import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { NotifyKind } from "../../bridge/interface";

const NEAR_BOTTOM = 90;
const BOTTOM_EPSILON = 20;
const AUTO_FILL_MARGIN = NEAR_BOTTOM + 24;
const SHOW_JUMP = 400;
const TOP_LOAD_THRESHOLD = 180;

export interface ScrollNotificationTarget {
  id: number;
  kind: NotifyKind;
  turnId?: string;
  requestId?: string;
}

export interface TopLoadOptions {
  loaded: boolean;
  hasMore: boolean;
  loadingMore: boolean;
  visible?: boolean;
  onLoadEarlier: () => void;
  notificationTarget?: ScrollNotificationTarget | null;
  onNotificationTargetApplied?: (id: number) => void;
}

interface PrependAnchor {
  key: string | null;
  offsetTop: number;
  offsetBottom: number;
  singleEntry: boolean;
  scrollHeight: number;
}

function escapeAttrValue(value: string): string {
  if (typeof CSS !== "undefined" && typeof CSS.escape === "function") {
    return CSS.escape(value);
  }
  return value.replace(/\\/g, "\\\\").replace(/"/g, '\\"');
}

function resolveNotificationAnchor(
  area: HTMLDivElement,
  target: ScrollNotificationTarget,
): HTMLElement | null {
  if (target.kind === "approval" || target.kind === "question") {
    if (target.requestId) {
      const exact = area.querySelector<HTMLElement>(
        `[data-request-id="${escapeAttrValue(target.requestId)}"][data-needs-input]`,
      );
      if (exact) return exact;
    }
    return (
      area.querySelector<HTMLElement>("[data-needs-input]") ??
      area.querySelector<HTMLElement>("[data-reply-start]")
    );
  }
  if (target.turnId) {
    const turn = area.querySelector<HTMLElement>(
      `[data-turn-id="${escapeAttrValue(target.turnId)}"]`,
    );
    if (turn) {
      return (
        turn.querySelector<HTMLElement>("[data-turn-reply-start]") ??
        turn.querySelector<HTMLElement>("[data-reply-start]") ??
        turn
      );
    }
  }
  return area.querySelector<HTMLElement>("[data-reply-start]");
}

function findAnchorNode(flowEl: HTMLDivElement, key: string): HTMLElement | null {
  for (const child of Array.from(flowEl.children)) {
    if (child instanceof HTMLElement && child.dataset.entryKey === key) {
      return child;
    }
  }
  return null;
}

export function useChatScroll(firstSeq: number | null, lastSeq: number, topLoad?: TopLoadOptions) {
  const scroll = useRef<HTMLDivElement>(null);
  const flow = useRef<HTMLDivElement>(null);
  const dock = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const jumping = useRef(false);
  const jumpTarget = useRef(0);
  const touching = useRef(false);
  const touchScrolled = useRef(false);
  const touchDeferredPin = useRef(false);
  const lastClientH = useRef(0);
  const lastScrollH = useRef(0);
  const lastScrollTop = useRef(0);
  const followRaf = useRef<number | null>(null);
  const suppressTopLoad = useRef(false);
  const pendingAnchor = useRef<PrependAnchor | null>(null);
  const prevFirstSeq = useRef<number | null>(firstSeq);
  const prevLastSeq = useRef(lastSeq);
  const prevLoadingMore = useRef(Boolean(topLoad?.loadingMore));
  const topLoadRef = useRef<TopLoadOptions | undefined>(topLoad);
  topLoadRef.current = topLoad;
  const [away, setAway] = useState(false);
  const [fresh, setFresh] = useState(false);
  const visible = topLoad?.visible ?? true;

  const pinBottom = (box: HTMLDivElement) => {
    jumping.current = false;
    const ch = box.clientHeight;
    const sh = box.scrollHeight;
    const next = Math.max(0, sh - ch);
    box.scrollTop = next;
    lastClientH.current = ch;
    lastScrollTop.current = next;
    lastScrollH.current = sh;
  };

  const alignToAnchor = (box: HTMLDivElement, target: HTMLElement | null) => {
    jumping.current = false;
    setFresh(false);
    if (!target) {
      pinBottom(box);
      stick.current = true;
      lastClientH.current = box.clientHeight;
      setAway(false);
      return;
    }
    const offset = target.getBoundingClientRect().top - box.getBoundingClientRect().top;
    box.scrollTop = Math.max(0, box.scrollTop + offset);
    const distance = box.scrollHeight - box.clientHeight - box.scrollTop;
    // 定位到待处理卡片或已完成答复开头时，仅当整段答复已完全落在底端才恢复贴底，避免略超一屏时开头被拉出视口。
    stick.current = distance <= BOTTOM_EPSILON;
    lastClientH.current = box.clientHeight;
    lastScrollH.current = box.scrollHeight;
    lastScrollTop.current = box.scrollTop;
    setAway(distance > SHOW_JUMP);
    if (box.scrollTop <= TOP_LOAD_THRESHOLD) {
      suppressTopLoad.current = true;
      window.requestAnimationFrame(() => {
        suppressTopLoad.current = false;
      });
    }
  };

  // 初次进入可见会话并读到历史时只定位一次；通知定位目标消费一次后清空，避免后续流式或重连重放。
  const opened = useRef(false);
  const appliedTargetId = useRef<number | null>(null);
  const notificationTarget = topLoad?.notificationTarget ?? null;
  const onNotificationTargetApplied = topLoad?.onNotificationTargetApplied;
  useLayoutEffect(() => {
    if (!visible) {
      opened.current = false;
      return;
    }
    const box = scroll.current;
    const area = flow.current;
    if (!topLoad?.loaded || !box || !area) return;
    if (notificationTarget && appliedTargetId.current !== notificationTarget.id) {
      opened.current = true;
      appliedTargetId.current = notificationTarget.id;
      alignToAnchor(box, resolveNotificationAnchor(area, notificationTarget));
      onNotificationTargetApplied?.(notificationTarget.id);
      return;
    }
    if (opened.current) return;
    opened.current = true;
    const target =
      area.querySelector<HTMLElement>("[data-needs-input]") ??
      area.querySelector<HTMLElement>("[data-reply-start]");
    alignToAnchor(box, target);
  }, [topLoad?.loaded, visible, notificationTarget, onNotificationTargetApplied]);

  const captureAnchor = () => {
    const el = scroll.current;
    const flowEl = flow.current;
    if (!el) return;
    let key: string | null = null;
    let offsetTop = 0;
    let offsetBottom = 0;
    let singleEntry = false;
    if (flowEl) {
      const items = Array.from(flowEl.children).filter(
        (c): c is HTMLElement => c instanceof HTMLElement && Boolean(c.dataset.entryKey),
      );
      singleEntry = items.length === 1;
      const scrollTop = el.scrollTop;
      // 优先选择当前视口内首个可见且非首条（避免首条跨页缝合换 key）的条目作为稳定 DOM 锚点。
      const picked =
        items.find((node, idx) => idx > 0 && node.offsetTop + node.offsetHeight > scrollTop) ??
        items.find((node) => node.offsetTop + node.offsetHeight > scrollTop) ??
        items[0];
      if (picked) {
        key = picked.dataset.entryKey ?? null;
        offsetTop = picked.offsetTop;
        offsetBottom = picked.offsetTop + picked.offsetHeight;
      }
    }
    pendingAnchor.current = {
      key,
      offsetTop,
      offsetBottom,
      singleEntry,
      scrollHeight: el.scrollHeight,
    };
  };

  const triggerLoadEarlier = () => {
    const loader = topLoadRef.current;
    if (!loader || !loader.hasMore || loader.loadingMore) return;
    captureAnchor();
    loader.onLoadEarlier();
  };

  // 加载态从 true 切回 false 时兜底清理过期锚点（防止请求失败或被丢弃时残留脏锚点）。
  useEffect(() => {
    const cur = Boolean(topLoad?.loadingMore);
    if (prevLoadingMore.current && !cur) {
      pendingAnchor.current = null;
    }
    prevLoadingMore.current = cur;
  }, [topLoad?.loadingMore]);

  // 向前翻页插入更早历史时，按真实 DOM 锚点位移同步补偿 scrollTop，保持当前阅读位置纹丝不动。
  useLayoutEffect(() => {
    const el = scroll.current;
    const flowEl = flow.current;
    const prev = prevFirstSeq.current;
    prevFirstSeq.current = firstSeq;
    if (!el) return;
    if (firstSeq !== null && prev !== null && firstSeq < prev) {
      const anchor = pendingAnchor.current;
      pendingAnchor.current = null;
      let delta = 0;
      let foundAnchor = false;
      if (anchor?.key && flowEl) {
        const node = findAnchorNode(flowEl, anchor.key);
        if (node) {
          foundAnchor = true;
          // 若翻页前仅 1 条跨页回合，新页可能在其内部前置大段内容，按底边位移可同时覆盖外部与内部增高。
          delta = anchor.singleEntry
            ? node.offsetTop + node.offsetHeight - anchor.offsetBottom
            : node.offsetTop - anchor.offsetTop;
        }
      }
      // 仅在真正未找到锚点时才回退到全高差，绝不把「锚点命中且位移为 0」误走全高回退吞进尾部流式增高。
      if (!foundAnchor) {
        const baseH = anchor?.scrollHeight ?? lastScrollH.current;
        if (baseH > 0) delta = el.scrollHeight - baseH;
      }
      if (delta > 0) {
        suppressTopLoad.current = true;
        el.scrollTop += delta;
        lastScrollTop.current = el.scrollTop;
        window.requestAnimationFrame(() => {
          suppressTopLoad.current = false;
        });
      }
    }
    lastScrollH.current = el.scrollHeight;
  }, [firstSeq]);

  // 若当前已加载内容不足以脱离贴底阈值且仍有更早历史，自动补拉一页铺满视口（消除 41~89px 翻页死区）。
  useEffect(() => {
    const el = scroll.current;
    if (!el || firstSeq === null || !topLoad?.hasMore || topLoad.loadingMore) return;
    if (el.clientHeight > 0 && el.scrollHeight <= el.clientHeight + AUTO_FILL_MARGIN) {
      triggerLoadEarlier();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [firstSeq, topLoad?.hasMore, topLoad?.loadingMore, topLoad?.onLoadEarlier]);

  // 尾部事件增长时：仍在底部则立刻同步贴底跟随，在上方浏览历史则仅点亮「新消息」胶囊绝不拉回；清屏复位时收起胶囊。
  useLayoutEffect(() => {
    const prev = prevLastSeq.current;
    prevLastSeq.current = lastSeq;
    if (lastSeq === 0) {
      stick.current = true;
      jumping.current = false;
      pendingAnchor.current = null;
      lastScrollTop.current = 0;
      setAway(false);
      setFresh(false);
      return;
    }
    if (prev <= 0 || lastSeq <= prev) return;
    if (stick.current) {
      const el = scroll.current;
      if (el && opened.current) {
        if (touching.current) touchDeferredPin.current = true;
        else pinBottom(el);
      }
      return;
    }
    setAway(true);
    setFresh(true);
  }, [lastSeq]);

  useEffect(() => {
    const el = scroll.current;
    if (el) {
      lastClientH.current = el.clientHeight;
      lastScrollH.current = el.scrollHeight;
      lastScrollTop.current = el.scrollTop;
    }
    let onContent: ResizeObserver | null = null;
    let onViewport: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      const pinIfSticky = () => {
        const box = scroll.current;
        if (!box) return;
        if (stick.current && !touching.current) {
          pinBottom(box);
        } else {
          if (stick.current && touching.current) touchDeferredPin.current = true;
          lastScrollH.current = box.scrollHeight;
        }
      };
      onContent = new ResizeObserver(pinIfSticky);
      onViewport = new ResizeObserver(() => {
        const box = scroll.current;
        if (!box) return;
        lastClientH.current = box.clientHeight;
        if (stick.current && !touching.current) {
          pinBottom(box);
        } else {
          if (stick.current && touching.current) touchDeferredPin.current = true;
          lastScrollH.current = box.scrollHeight;
        }
      });
      if (flow.current) onContent.observe(flow.current);
      if (dock.current) onContent.observe(dock.current);
      if (el) onViewport.observe(el);
    }
    const abortJump = (box: HTMLDivElement) => {
      if (!jumping.current) return;
      jumping.current = false;
      const dist = box.scrollHeight - box.scrollTop - box.clientHeight;
      if (dist >= NEAR_BOTTOM) stick.current = false;
    };
    const onWheel = (e: WheelEvent) => {
      const box = scroll.current;
      if (!box) return;
      if (e.deltaY < 0 && box.scrollTop > 0) {
        jumping.current = false;
        stick.current = false;
        return;
      }
      abortJump(box);
    };
    const onTouchStart = () => {
      touching.current = true;
      touchScrolled.current = false;
      touchDeferredPin.current = false;
      if (scroll.current) abortJump(scroll.current);
    };
    const onTouchEnd = () => {
      if (!touching.current) return;
      touching.current = false;
      const box = scroll.current;
      // 仅按住或轻点、并未实际向上滚离底部，且期间推迟过贴底时，松手后恢复贴底，不干扰正常上拂惯性。
      if (box && stick.current && !touchScrolled.current && touchDeferredPin.current) {
        pinBottom(box);
      }
      touchScrolled.current = false;
      touchDeferredPin.current = false;
    };
    const onPointerDown = () => {
      if (scroll.current) abortJump(scroll.current);
    };
    const onKeyDown = () => {
      if (scroll.current) abortJump(scroll.current);
    };
    const onScrollEnd = () => {
      const box = scroll.current;
      if (!box || !jumping.current) return;
      jumping.current = false;
      const dist = box.scrollHeight - box.scrollTop - box.clientHeight;
      stick.current = dist < NEAR_BOTTOM;
    };
    el?.addEventListener("wheel", onWheel, { passive: true });
    el?.addEventListener("touchstart", onTouchStart, { passive: true });
    window.addEventListener("touchend", onTouchEnd, { passive: true });
    window.addEventListener("touchcancel", onTouchEnd, { passive: true });
    el?.addEventListener("pointerdown", onPointerDown, { passive: true });
    el?.addEventListener("keydown", onKeyDown, { passive: true });
    el?.addEventListener("scrollend", onScrollEnd, { passive: true });
    return () => {
      el?.removeEventListener("wheel", onWheel);
      el?.removeEventListener("touchstart", onTouchStart);
      window.removeEventListener("touchend", onTouchEnd);
      window.removeEventListener("touchcancel", onTouchEnd);
      el?.removeEventListener("pointerdown", onPointerDown);
      el?.removeEventListener("keydown", onKeyDown);
      el?.removeEventListener("scrollend", onScrollEnd);
      onContent?.disconnect();
      onViewport?.disconnect();
      if (followRaf.current !== null) {
        window.cancelAnimationFrame(followRaf.current);
        followRaf.current = null;
      }
    };
  }, []);

  const onScroll = () => {
    const el = scroll.current;
    if (!el) return;
    const prevTop = lastScrollTop.current;
    const prevClientH = lastClientH.current;
    const prevScrollH = lastScrollH.current;
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (el.clientHeight !== prevClientH) {
      lastClientH.current = el.clientHeight;
      const clampedByResize =
        el.clientHeight > prevClientH &&
        (dist <= BOTTOM_EPSILON ||
          (prevScrollH > 0 &&
            el.scrollTop >= Math.max(0, prevScrollH - el.clientHeight) - BOTTOM_EPSILON));
      // 纯视口缩放（软键盘收放、发消息清空输入栏/图片托盘导致容器增高或调窗）且仍贴底时保持吸底，不吞掉用户主动上滑。
      if (
        prevClientH > 0 &&
        stick.current &&
        !touching.current &&
        (el.scrollTop >= prevTop || clampedByResize)
      ) {
        pinBottom(el);
        return;
      }
    }
    lastScrollTop.current = el.scrollTop;
    lastScrollH.current = el.scrollHeight;
    const movingUp = el.scrollTop < prevTop;
    if (jumping.current) {
      if (dist < NEAR_BOTTOM) {
        jumping.current = false;
        stick.current = true;
        return;
      }
      // 不依赖 scrollend：已抵达本次跳底目标时立刻解锁并补齐期间新增高度；停止向下推进则立即释放锁定。
      if (el.scrollTop >= jumpTarget.current - BOTTOM_EPSILON) {
        pinBottom(el);
        stick.current = true;
        return;
      }
      if (el.scrollTop > prevTop) return;
      jumping.current = false;
      stick.current = false;
    }
    // 用户明确向上滚离底部（哪怕小于 NEAR_BOTTOM）立即松开吸底；仅按住未上滚时保持原贴底状态。
    if (movingUp && dist > BOTTOM_EPSILON) {
      if (touching.current) touchScrolled.current = true;
      stick.current = false;
    } else if (touching.current && stick.current) {
      return;
    } else {
      stick.current = dist < NEAR_BOTTOM;
    }
    if (stick.current) {
      setAway(false);
      setFresh(false);
    } else if (dist > SHOW_JUMP) {
      setAway(true);
    }
    const loader = topLoadRef.current;
    if (
      !suppressTopLoad.current &&
      movingUp &&
      loader?.hasMore &&
      !loader.loadingMore &&
      !stick.current &&
      el.scrollTop <= TOP_LOAD_THRESHOLD
    ) {
      triggerLoadEarlier();
    }
  };

  const followIfSticky = useCallback(() => {
    const el = scroll.current;
    if (!el || !stick.current) return;
    if (!touching.current) pinBottom(el);
    if (followRaf.current !== null) window.cancelAnimationFrame(followRaf.current);
    followRaf.current = window.requestAnimationFrame(() => {
      followRaf.current = null;
      const box = scroll.current;
      if (box && stick.current && !touching.current) pinBottom(box);
    });
  }, []);

  const unstick = useCallback(() => {
    jumping.current = false;
    stick.current = false;
  }, []);

  const jump = () => {
    const el = scroll.current;
    stick.current = true;
    jumping.current = true;
    setAway(false);
    setFresh(false);
    const targetTop = el ? Math.max(0, el.scrollHeight - el.clientHeight) : 0;
    jumpTarget.current = targetTop;
    el?.scrollTo({ top: targetTop, behavior: "smooth" });
    if (el) {
      const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
      if (dist < NEAR_BOTTOM) {
        jumping.current = false;
        lastScrollTop.current = el.scrollTop;
      }
    }
  };

  return { scroll, flow, dock, away, fresh, onScroll, jump, unstick, followIfSticky };
}
