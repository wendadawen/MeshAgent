// 对话滚动控制器核心原语：从 useChatScroll 抽离测量、锚点回补、贴底与切窗动作，守住 Hook 体量与单职责。

import type { RefObject } from "react";
import {
  alignToViewportAnchor,
  buildOffsets,
  capturePrependAnchor,
  captureViewportAnchor,
  CHAT_VIRTUAL_THRESHOLD,
  computeChatWindow,
  sameWindowIndices,
  type ChatScrollOptions,
  type ChatScrollState,
} from "./chatWindow";
import { canFollowBottom, getCachedOffsets, needsWindowShift } from "./chatScrollObserver";

export const BOTTOM_EPSILON = 20;
export const SHOW_JUMP = 400;
export const TOP_LOAD_THRESHOLD = 180;

export interface ChatScrollWindowState {
  vh: number;
  top: number;
  epoch: number;
  released: string | null;
}

export interface ChatScrollActionsDeps {
  state: ChatScrollState;
  optsRef: RefObject<ChatScrollOptions>;
  scrollRef: RefObject<HTMLDivElement | null>;
  flowRef: RefObject<HTMLDivElement | null>;
  setPill: (next: "none" | "jump" | "fresh") => void;
  setWin: (updater: (prev: ChatScrollWindowState) => ChatScrollWindowState) => void;
}

/** 取消所有挂起的滚动/抑制 rAF 句柄，确保组件卸载零泄漏。 */
export function cancelScrollRafs(s: ChatScrollState) {
  if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
  if (s.windowRaf !== null) window.cancelAnimationFrame(s.windowRaf);
  if (s.resizeRaf !== null) window.cancelAnimationFrame(s.resizeRaf);
  if (s.suppressTopRaf !== null) window.cancelAnimationFrame(s.suppressTopRaf);
  if (s.suppressFollowRaf !== null) window.cancelAnimationFrame(s.suppressFollowRaf);
  s.followRaf = s.windowRaf = s.resizeRaf = s.suppressTopRaf = s.suppressFollowRaf = null;
}

export function createChatScrollActions(deps: ChatScrollActionsDeps) {
  const { state: s, optsRef, scrollRef, flowRef, setPill, setWin } = deps;

  const getOffsets = () =>
    getCachedOffsets(
      s.offsetCache,
      optsRef.current.entries,
      s.heights,
      s.heightsVersion,
      buildOffsets,
    );

  const syncMetrics = (box: HTMLDivElement) => {
    Object.assign(s, {
      lastClientH: box.clientHeight,
      lastScrollH: box.scrollHeight,
      lastScrollTop: box.scrollTop,
    });
  };

  const setProgrammaticScroll = (box: HTMLDivElement, nextTop: number) => {
    const prevTop = box.scrollTop;
    const clamped = Math.max(0, nextTop);
    box.scrollTop = clamped;
    // 仅在 scrollTop 真实发生位移时武装吞事件标记，避免无位移赋值吞掉用户后续微滚。
    s.programmaticTop = Math.abs(box.scrollTop - prevTop) >= 0.5 ? box.scrollTop : null;
    syncMetrics(box);
  };

  const syncWindowTop = (
    box: HTMLDivElement,
    opts?: { captureAnchor?: boolean; force?: boolean },
  ) => {
    const top = Math.round(box.scrollTop);
    const curEntries = optsRef.current.entries;
    if (curEntries.length <= CHAT_VIRTUAL_THRESHOLD || s.vh <= 0) return;
    const isTail = !s.opened || (s.stick && !s.jumping);
    const table = getOffsets();
    const force = Boolean(opts?.force);
    if (
      !force &&
      !isTail &&
      s.focusIndex === null &&
      !needsWindowShift(
        s.range,
        curEntries,
        s.heights,
        top,
        s.vh,
        Boolean(optsRef.current.narrow),
        table.offsets,
      )
    ) {
      return;
    }
    const nextRange = computeChatWindow(curEntries, s.heights, top, s.vh, isTail, s.focusIndex, {
      narrow: optsRef.current.narrow,
      offsets: table,
    });
    const shouldUpdate = force || !sameWindowIndices(nextRange, s.range) || s.focusIndex !== null;
    if (!shouldUpdate) return;
    if (opts?.captureAnchor && !s.stick && s.opened && !s.jumping) {
      // 仅确认即将切窗时采样文档坐标锚点，减少无谓 getBoundingClientRect 读取。
      s.viewAnchor = captureViewportAnchor(box, flowRef.current);
    }
    // force 更新在 top 未变时也递增 epoch，确保 stick/heights 切换能触发重算。
    setWin((w) => (w.top === top ? { ...w, epoch: w.epoch + 1 } : { ...w, top }));
  };

  const alignViewport = (box: HTMLDivElement) => {
    const adjusted = alignToViewportAnchor(box, flowRef.current, s.viewAnchor);
    if (adjusted) {
      const prevTop = s.lastScrollTop;
      s.programmaticTop = Math.abs(box.scrollTop - prevTop) >= 0.5 ? box.scrollTop : null;
      syncMetrics(box);
      syncWindowTop(box);
    }
    return adjusted;
  };

  const suppressTopBriefly = () => {
    s.suppressTopLoad = true;
    if (s.suppressTopRaf !== null) window.cancelAnimationFrame(s.suppressTopRaf);
    s.suppressTopRaf = window.requestAnimationFrame(() => {
      s.suppressTopRaf = null;
      s.suppressTopLoad = false;
    });
  };

  const suppressFollowBriefly = () => {
    s.suppressFollow = true;
    if (s.suppressFollowRaf !== null) window.cancelAnimationFrame(s.suppressFollowRaf);
    s.suppressFollowRaf = window.requestAnimationFrame(() => {
      s.suppressFollowRaf = null;
      s.suppressFollow = false;
    });
  };

  const pinBottom = (box: HTMLDivElement) => {
    s.jumping = false;
    setProgrammaticScroll(box, box.scrollHeight - box.clientHeight);
    s.viewAnchor = null;
  };

  const settleJump = (box: HTMLDivElement) => {
    s.stick = true;
    pinBottom(box);
    syncWindowTop(box, { force: true });
  };

  // 唯一贴底入口。视口变高把滚动夹住时仍钉底；用户主动上滑则放过。
  const followBottom = (box: HTMLDivElement): boolean => {
    if (!canFollowBottom(box, s, optsRef.current.visible === false, BOTTOM_EPSILON)) return false;
    pinBottom(box);
    return true;
  };

  const alignToAnchor = (box: HTMLDivElement, target: HTMLElement | null) => {
    s.jumping = false;
    if (!target) {
      settleJump(box);
      setPill("none");
      return;
    }
    const delta = target.getBoundingClientRect().top - box.getBoundingClientRect().top;
    setProgrammaticScroll(box, box.scrollTop + delta);
    const distance = s.lastScrollH - s.lastScrollTop - s.lastClientH;
    s.stick = distance <= BOTTOM_EPSILON;
    s.viewAnchor = s.stick ? null : captureViewportAnchor(box, flowRef.current);
    setPill(distance > SHOW_JUMP ? "jump" : "none");
    if (box.scrollTop <= TOP_LOAD_THRESHOLD) suppressTopBriefly();
    syncWindowTop(box, { force: true });
  };

  const triggerLoadEarlier = () => {
    const cur = optsRef.current;
    if (!scrollRef.current || !cur.hasMore || cur.loadingMore || cur.connected === false) return;
    s.pendingAnchor = capturePrependAnchor(scrollRef.current, flowRef.current);
    s.viewAnchor = captureViewportAnchor(scrollRef.current, flowRef.current);
    cur.onLoadEarlier();
  };

  return {
    getOffsets,
    syncMetrics,
    setProgrammaticScroll,
    syncWindowTop,
    alignViewport,
    suppressTopBriefly,
    suppressFollowBriefly,
    pinBottom,
    settleJump,
    followBottom,
    alignToAnchor,
    triggerLoadEarlier,
  };
}
