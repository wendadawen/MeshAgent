// 对话滚动控制器核心原语：从 useChatScroll 抽离测量、锚点回补、贴底与切窗动作，守住 Hook 体量与单职责。

import type { Dispatch, RefObject, SetStateAction } from "react";
import {
  alignToViewportAnchor,
  capturePrependAnchor,
  captureViewportAnchor,
  CHAT_VIRTUAL_THRESHOLD,
  computeChatWindow,
  computePrependDelta,
  ESTIMATED_ENTRY_H,
  findEntryNode,
  getCachedOffsets,
  sameWindowIndices,
  type ChatScrollOptions,
  type ChatScrollState,
  type ChatWindowRange,
} from "./chatWindow";
import { canFollowBottom, needsWindowShift } from "./chatScrollObserver";
import { NEAR_BOTTOM } from "./chatScrollInput";
import {
  computeRestoredScrollTop,
  forgetScrollPosition,
  type SavedScrollPosition,
} from "./scrollMemory";

export const BOTTOM_EPSILON = 36;
export const SHOW_JUMP = 400;
const TOP_LOAD_THRESHOLD = 180;
const AUTO_FILL_MARGIN = NEAR_BOTTOM + 24;

/** 判断当前时间线是否满足不足一屏时自动续拉更早历史的前置条件（单一真源）。 */
export function canAutoFillTimeline(opts: ChatScrollOptions): boolean {
  return Boolean(
    opts.loaded &&
    (opts.visible ?? true) &&
    (opts.connected ?? true) &&
    !opts.loadEarlierFailed &&
    opts.firstSeq !== null &&
    opts.hasMore &&
    !opts.loadingMore,
  );
}

export interface ChatScrollWindowState {
  vh: number;
  top: number;
  epoch: number;
  released: string | null;
}

export type ScrollPillState = "none" | "jump" | "fresh";

interface ChatScrollActionsDeps {
  state: ChatScrollState;
  optsRef: RefObject<ChatScrollOptions>;
  scrollRef: RefObject<HTMLDivElement | null>;
  flowRef: RefObject<HTMLDivElement | null>;
  setPill: Dispatch<SetStateAction<ScrollPillState>>;
  setWin: Dispatch<SetStateAction<ChatScrollWindowState>>;
}

/** 取消所有挂起的滚动/抑制 rAF 与跳底超时句柄，确保组件卸载零泄漏。 */
export function cancelScrollRafs(s: ChatScrollState) {
  if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
  if (s.windowRaf !== null) window.cancelAnimationFrame(s.windowRaf);
  if (s.resizeRaf !== null) window.cancelAnimationFrame(s.resizeRaf);
  if (s.skipRaf !== null) window.cancelAnimationFrame(s.skipRaf);
  if (s.suppressTopRaf !== null) window.cancelAnimationFrame(s.suppressTopRaf);
  if (s.suppressFollowRaf !== null) window.cancelAnimationFrame(s.suppressFollowRaf);
  if (s.jumpTimer !== null) window.clearTimeout(s.jumpTimer);
  s.followRaf =
    s.windowRaf =
    s.resizeRaf =
    s.skipRaf =
    s.suppressTopRaf =
    s.suppressFollowRaf =
    s.jumpTimer =
      null;
}

export function createChatScrollActions(deps: ChatScrollActionsDeps) {
  const { state: s, optsRef, scrollRef, flowRef, setPill, setWin } = deps;

  const getOffsets = () =>
    getCachedOffsets(
      s.offsetCache,
      optsRef.current.entries,
      s.heights,
      s.heightsVersion,
      optsRef.current.firstSeq,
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
    const prevTop = s.lastScrollTop;
    const adjusted = alignToViewportAnchor(box, flowRef.current, s.viewAnchor, prevTop);
    if (adjusted) {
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
    if (s.jumpTimer !== null) {
      window.clearTimeout(s.jumpTimer);
      s.jumpTimer = null;
    }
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
    if (s.stick) {
      // 贴底态自动补页（如 canAutoFill）绝不写入 viewAnchor，避免前插污染贴底跟随。
      s.pendingAnchor = null;
      s.viewAnchor = null;
    } else {
      s.pendingAnchor = capturePrependAnchor(scrollRef.current, flowRef.current);
      s.viewAnchor = captureViewportAnchor(scrollRef.current, flowRef.current);
    }
    cur.onLoadEarlier();
  };

  /** 内容不足一屏（含回合折叠收缩后）自动续拉更早历史；按首条序列与条数防重入避免连环空拉。 */
  const maybeAutoFill = (box: HTMLDivElement): boolean => {
    const cur = optsRef.current;
    if (!canAutoFillTimeline(cur) || box.clientHeight <= 0) return false;
    if (box.scrollHeight > box.clientHeight + AUTO_FILL_MARGIN) return false;
    const fillKey = `${cur.firstSeq}:${cur.entries.length}`;
    if (s.lastAutoFillKey === fillKey) return false;
    s.lastAutoFillKey = fillKey;
    triggerLoadEarlier();
    return true;
  };

  const scrollToSearchMatch = (matchKey: string, focusKey: string) => {
    const area = flowRef.current;
    if (!area) return;
    const targetNode = findEntryNode(area, matchKey);
    if (!targetNode) return;
    s.lastMatchKey = focusKey;
    s.jumping = s.stick = false;
    suppressTopBriefly();
    const box = scrollRef.current;
    if (box) {
      const boxRect = box.getBoundingClientRect();
      const targetRect = targetNode.getBoundingClientRect();
      if (boxRect.height > 0 && targetRect.height > 0) {
        const delta = targetRect.top - boxRect.top - (boxRect.height - targetRect.height) / 2;
        setProgrammaticScroll(box, box.scrollTop + delta);
        s.viewAnchor = captureViewportAnchor(box, area);
        syncWindowTop(box);
        return;
      }
    }
    targetNode.scrollIntoView?.({ block: "center", behavior: "smooth" });
  };

  const handleScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    const ch = el.clientHeight;
    const sh = el.scrollHeight;
    const st = el.scrollTop;
    if (s.programmaticTop !== null) {
      const expected = s.programmaticTop;
      s.programmaticTop = null;
      if (ch === s.lastClientH && Math.abs(st - expected) <= 2) {
        s.lastClientH = ch;
        s.lastScrollH = sh;
        s.lastScrollTop = st;
        return;
      }
    }
    const { lastScrollTop: prevTop, lastClientH: prevClientH, lastScrollH: prevScrollH } = s;
    const dist = sh - st - ch;
    if (ch !== prevClientH) {
      if (followBottom(el) || el.scrollTop !== st) return;
    }
    s.lastClientH = ch;
    s.lastScrollH = sh;
    s.lastScrollTop = st;
    if (s.windowRaf === null) {
      s.windowRaf = window.requestAnimationFrame(() => {
        s.windowRaf = null;
        const box = scrollRef.current;
        if (!box) return;
        if (s.opened && !s.stick && !s.jumping) {
          s.viewAnchor = captureViewportAnchor(box, flowRef.current);
        }
        if (optsRef.current.entries.length > CHAT_VIRTUAL_THRESHOLD && s.vh > 0) {
          syncWindowTop(box, { captureAnchor: false });
        }
      });
    }
    const clampedByShrink = prevScrollH > 0 && sh < prevScrollH && dist <= 1;
    const movingUp = st < prevTop && !clampedByShrink;
    if (s.jumping) {
      if (dist < NEAR_BOTTOM || st >= s.jumpTarget - BOTTOM_EPSILON) {
        settleJump(el);
        return;
      }
      // 仅在用户主动向上回滚时取消平滑跳底，避免切窗重排触发的 0px 同位滚动事件掐断 jump。
      if (st >= prevTop - 1) return;
      s.jumping = s.stick = false;
    }
    const wasStick = s.stick;
    if (movingUp && dist > BOTTOM_EPSILON) {
      if (s.touch !== "idle") s.touch = "scrolled";
      s.stick = false;
    } else if (s.touch !== "idle" && s.stick) return;
    else if (s.stick) s.stick = dist <= BOTTOM_EPSILON;
    else if (st > prevTop && dist <= BOTTOM_EPSILON) {
      // 非贴底态仅在用户真实向下滚回底部时恢复吸底，绝不因下方回合折叠/输入舱收起被动夹底误锁贴底。
      s.stick = true;
    }
    if (wasStick && !s.stick) {
      s.viewAnchor = captureViewportAnchor(el, flowRef.current);
      syncWindowTop(el, { force: true });
    }
    if (s.stick) {
      s.viewAnchor = null;
      setPill("none");
      forgetScrollPosition(optsRef.current.memoryKey);
    } else if (dist > SHOW_JUMP) {
      setPill((p) => (p === "none" ? "jump" : p));
    }
    if (!s.suppressTopLoad && movingUp && (!s.stick || dist > 1) && st <= TOP_LOAD_THRESHOLD) {
      triggerLoadEarlier();
    }
  };

  const followOnSend = () => {
    const cur = scrollRef.current;
    // 用户主动发出新消息时始终切回底部跟随，避免从长回复开头或上文追问后看不见刚发出的消息与回复。
    if (s.skipRaf !== null) {
      window.cancelAnimationFrame(s.skipRaf);
      s.skipRaf = null;
    }
    Object.assign(s, {
      stick: true,
      jumping: false,
      skipPin: false,
      suppressFollow: false,
      touch: "idle",
      touchX: null,
      touchY: null,
      touchStartTop: null,
      topPullFired: false,
      viewAnchor: null,
    });
    if (s.focusKey) {
      setWin((w) => (w.released === s.focusKey ? w : { ...w, released: s.focusKey }));
    }
    setPill("none");
    forgetScrollPosition(optsRef.current.memoryKey);
    // 若虚拟窗口尚未覆盖尾部，先触发切窗挂载尾条再贴底，消除先闪一整屏空白垫片再二次跳动。
    if (cur && optsRef.current.entries.length > CHAT_VIRTUAL_THRESHOLD) {
      syncWindowTop(cur, { force: true });
    }
    if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
    s.followRaf = window.requestAnimationFrame(() => {
      const box = scrollRef.current;
      if (!box || !s.stick) {
        s.followRaf = null;
        return;
      }
      settleJump(box);
      s.followRaf = window.requestAnimationFrame(() => {
        s.followRaf = null;
        if (scrollRef.current && s.stick) pinBottom(scrollRef.current);
      });
    });
  };

  const jump = () => {
    const el = scrollRef.current;
    if (s.skipRaf !== null) {
      window.cancelAnimationFrame(s.skipRaf);
      s.skipRaf = null;
    }
    Object.assign(s, { stick: true, jumping: true, skipPin: false });
    if (s.focusKey) setWin((w) => ({ ...w, released: s.focusKey }));
    setPill("none");
    if (s.jumpTimer !== null) window.clearTimeout(s.jumpTimer);
    s.jumpTimer = null;
    if (!el) {
      s.jumpTarget = 0;
      return;
    }
    const target = Math.max(0, el.scrollHeight - el.clientHeight);
    s.jumpTarget = target;
    el.scrollTo({ top: target, behavior: "smooth" });
    if (target - el.scrollTop < NEAR_BOTTOM) settleJump(el);
    else {
      s.jumpTimer = window.setTimeout(() => {
        s.jumpTimer = null;
        if (scrollRef.current && s.jumping && s.stick) settleJump(scrollRef.current);
      }, 800);
    }
  };

  const reconcileVirtualLayout = (
    box: HTMLDivElement,
    area: HTMLDivElement,
    range: ChatWindowRange,
    winTop: number,
    winVh: number,
    narrow: boolean,
    spacerChanged: boolean,
  ) => {
    if (s.stick) {
      if (spacerChanged) pinBottom(box);
      return;
    }
    const aligned = s.viewAnchor ? alignViewport(box) : null;
    const actualTop = Math.round(box.scrollTop);
    if (aligned === null || spacerChanged) {
      s.viewAnchor = captureViewportAnchor(box, area);
    }
    // 仅在丢锚露白或真实逼近已挂载边界时切窗，绝不在尾部来新消息时按滞后坐标强切视口。
    const outOfBuffer = needsWindowShift(
      range,
      optsRef.current.entries,
      s.heights,
      actualTop,
      winVh,
      narrow,
      getOffsets().offsets,
    );
    if ((aligned === null && Math.abs(actualTop - winTop) > 2) || outOfBuffer) {
      if (!s.viewAnchor) s.viewAnchor = captureViewportAnchor(box, area);
      setWin((w) => (w.top === actualTop ? w : { ...w, top: actualTop }));
    }
  };

  const restoreSavedPosition = (
    box: HTMLDivElement,
    area: HTMLDivElement,
    saved: SavedScrollPosition,
  ) => {
    s.stick = false;
    s.jumping = false;
    setProgrammaticScroll(box, computeRestoredScrollTop(box, area, saved));
    const distance = box.scrollHeight - box.scrollTop - box.clientHeight;
    s.stick = distance <= BOTTOM_EPSILON;
    s.viewAnchor = s.stick ? null : captureViewportAnchor(box, area);
    setPill(s.stick ? "none" : distance > SHOW_JUMP ? "jump" : "none");
    if (box.scrollTop <= TOP_LOAD_THRESHOLD) suppressTopBriefly();
    syncWindowTop(box);
  };

  const compensatePrepend = (el: HTMLDivElement, addedCount: number, winVh: number) => {
    const pendingAnchor = s.pendingAnchor;
    s.pendingAnchor = null;
    if (s.stick && !s.jumping) {
      // 贴底态自动补页（canAutoFill）维持钉底，绝不污染 viewAnchor 或压制后续跟底。
      pinBottom(el);
      suppressTopBriefly();
      return;
    }
    const virtualized = optsRef.current.entries.length > CHAT_VIRTUAL_THRESHOLD && winVh > 0;
    const aligned = virtualized && s.viewAnchor ? alignViewport(el) : null;
    const fallback =
      aligned !== null
        ? 0
        : virtualized && s.viewAnchor
          ? addedCount * ESTIMATED_ENTRY_H
          : computePrependDelta(el, flowRef.current, pendingAnchor, s.lastScrollH);
    if (fallback > 0) {
      setProgrammaticScroll(el, el.scrollTop + fallback);
      syncWindowTop(el);
    }
    if (aligned || fallback > 0) {
      suppressTopBriefly();
      s.viewAnchor = captureViewportAnchor(el, flowRef.current);
      suppressFollowBriefly();
    }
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
    maybeAutoFill,
    scrollToSearchMatch,
    reconcileVirtualLayout,
    restoreSavedPosition,
    compensatePrepend,
    handleScroll,
    followOnSend,
    jump,
  };
}
