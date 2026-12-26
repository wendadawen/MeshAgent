// 对话滚动控制器核心原语：从 useChatScroll 抽离测量、锚点回补、贴底与切窗动作，守住 Hook 体量与单职责。

import type { Dispatch, RefObject, SetStateAction } from "react";
import type { NotifyKind } from "../../bridge/interface";
import {
  alignToViewportAnchor,
  ANCHOR_BOTTOM_GAP,
  ANCHOR_TOP_GAP,
  BOTTOM_EPSILON,
  capturePrependAnchor,
  captureViewportAnchor,
  CHAT_VIRTUAL_THRESHOLD,
  computeChatWindow,
  computePrependDelta,
  distBottom,
  entryHeight,
  estimateEntryHeight,
  findEntryNode,
  getCachedOffsets,
  sameWindowIndices,
  type ChatScrollOptions,
  type ChatScrollState,
  type ChatWindowRange,
} from "./chatWindow";
import { canFollowBottom, needsWindowShift } from "./chatScrollObserver";
import {
  AUTO_FILL_MARGIN,
  canAutoFillTimeline,
  cancelScrollRafs,
  getPillThresholds,
  NEAR_BOTTOM,
  prefersReducedMotion,
  SHOW_JUMP,
  TOP_LOAD_COOLDOWN_MS,
  TOP_LOAD_THRESHOLD,
} from "./chatScrollInput";
import {
  computeRestoredScrollTop,
  forgetScrollPosition,
  type SavedScrollPosition,
} from "./scrollMemory";

export { BOTTOM_EPSILON, canAutoFillTimeline, cancelScrollRafs, getPillThresholds, SHOW_JUMP };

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

export function createChatScrollActions(deps: ChatScrollActionsDeps) {
  const { state: s, optsRef, scrollRef, flowRef, setPill, setWin } = deps;
  // 记录因上方折叠导致浏览器被动夹底前的 scrollTop，避免 handleScroll 覆盖后失效。
  let preClampTop: number | null = null;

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

  // 只做纯锚点回补，禁止同帧反向调用 syncWindowTop 触发立刻裁剪（根治上滑虚拟化乒乓循环）。
  const alignViewport = (box: HTMLDivElement) => {
    const prevTop = preClampTop ?? s.lastScrollTop;
    preClampTop = null;
    const adjusted = alignToViewportAnchor(box, flowRef.current, s.viewAnchor, prevTop);
    if (adjusted) {
      s.programmaticTop = Math.abs(box.scrollTop - prevTop) >= 0.5 ? box.scrollTop : null;
      syncMetrics(box);
    }
    return adjusted;
  };

  const suppressTopBriefly = () => {
    s.suppressTopLoad = true;
    if (s.suppressTopTimer !== null) window.clearTimeout(s.suppressTopTimer);
    s.suppressTopTimer = window.setTimeout(() => {
      s.suppressTopTimer = null;
      s.suppressTopLoad = false;
    }, TOP_LOAD_COOLDOWN_MS);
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

  const alignToAnchor = (box: HTMLDivElement, target: HTMLElement | null, kind?: NotifyKind) => {
    s.jumping = false;
    if (!target) {
      settleJump(box);
      setPill("none");
      return;
    }
    const boxRect = box.getBoundingClientRect();
    const targetRect = target.getBoundingClientRect();
    const viewH = boxRect.height > 0 ? boxRect.height : box.clientHeight;
    let desiredOffset = viewH > 0 ? ANCHOR_TOP_GAP : 0;
    if (viewH > 0 && (kind === "approval" || kind === "question")) {
      // 待审批/待提问对齐至视口中下区域，保留上方 ~35% 上下文可见且避免卡片底边裁切。
      const idealTop = Math.round(viewH * 0.35);
      desiredOffset =
        targetRect.height > 0
          ? Math.max(
              ANCHOR_TOP_GAP,
              Math.min(idealTop, viewH - ANCHOR_BOTTOM_GAP - targetRect.height),
            )
          : idealTop;
    } else if (viewH > 0 && kind === "failed") {
      // 失败回合优先让错误区与重试按钮完整落入视口下半区可见。
      desiredOffset =
        targetRect.height > 0
          ? Math.max(ANCHOR_TOP_GAP, viewH - ANCHOR_BOTTOM_GAP - targetRect.height)
          : Math.round(viewH * 0.55);
    }
    const delta = targetRect.top - boxRect.top - desiredOffset;
    setProgrammaticScroll(box, box.scrollTop + delta);
    const distance = s.lastScrollH - s.lastScrollTop - s.lastClientH;
    s.stick = distance <= BOTTOM_EPSILON;
    s.viewAnchor = s.stick ? null : captureViewportAnchor(box, flowRef.current);
    const { showAt } = getPillThresholds(box.clientHeight);
    setPill(!s.stick && distance > showAt ? "jump" : "none");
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
      s.pendingAnchor = capturePrependAnchor(scrollRef.current, flowRef.current, cur.entries);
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
    const partHit = targetNode.querySelector<HTMLElement>("[data-search-part-hit]");
    const hitNode = partHit ?? targetNode;
    s.lastMatchKey = focusKey;
    s.jumping = s.stick = false;
    suppressTopBriefly();
    const box = scrollRef.current;
    if (box) {
      const boxRect = box.getBoundingClientRect();
      const targetRect = hitNode.getBoundingClientRect();
      if (boxRect.height > 0 && targetRect.height > 0) {
        const anchorRect =
          targetRect.height > boxRect.height * 0.75
            ? (hitNode.querySelector<HTMLElement>("mark")?.getBoundingClientRect() ?? targetRect)
            : targetRect;
        const delta =
          anchorRect.height > boxRect.height * 0.75
            ? anchorRect.top - (boxRect.top + ANCHOR_TOP_GAP)
            : anchorRect.top - boxRect.top - (boxRect.height - anchorRect.height) / 2;
        setProgrammaticScroll(box, box.scrollTop + delta);
        const distance = box.scrollHeight - box.scrollTop - box.clientHeight;
        s.stick = distance <= BOTTOM_EPSILON;
        s.viewAnchor = s.stick ? null : captureViewportAnchor(box, area);
        const { showAt } = getPillThresholds(box.clientHeight);
        setPill(!s.stick && distance > showAt ? "jump" : "none");
        syncWindowTop(box);
        return;
      }
    }
    hitNode.scrollIntoView?.({
      block: "center",
      behavior: prefersReducedMotion() ? "auto" : "smooth",
    });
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
    if (clampedByShrink && st < prevTop) {
      preClampTop = preClampTop !== null ? Math.max(preClampTop, prevTop) : prevTop;
    } else if (dist > 2 || (st < prevTop && !clampedByShrink)) {
      preClampTop = null;
    }
    const movingUp = st < prevTop && !clampedByShrink;
    if (optsRef.current.entries.length > CHAT_VIRTUAL_THRESHOLD && s.vh > 0) {
      const tbl = getOffsets().offsets;
      const mTop = tbl[s.range.start] ?? 0;
      const endItem = optsRef.current.entries[s.range.end];
      const mBot = (tbl[s.range.end] ?? 0) + (endItem ? entryHeight(endItem, s.heights) : 0);
      if (st + ch < mTop || st > mBot) {
        if (s.windowRaf !== null) {
          window.cancelAnimationFrame(s.windowRaf);
          s.windowRaf = null;
        }
        syncWindowTop(el, { captureAnchor: false, force: true });
      }
    }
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
    else if (s.stick) {
      // 贴底态下向下滚或流式内容瞬间拉高均不应脱底，只有主动上滚才会释放 stick。
    } else if (st > prevTop && dist <= BOTTOM_EPSILON) {
      // 非贴底态仅在用户真实向下滚回底部时恢复吸底，绝不因下方回合折叠/输入舱收起被动夹底误锁贴底。
      s.stick = true;
    }
    if (wasStick && !s.stick) {
      s.viewAnchor = captureViewportAnchor(el, flowRef.current);
      syncWindowTop(el, { force: true });
    }
    const { showAt, hideAt } = getPillThresholds(ch);
    if (s.stick) {
      s.viewAnchor = null;
      setPill("none");
      forgetScrollPosition(optsRef.current.memoryKey);
    } else if (dist <= hideAt) {
      setPill("none");
    } else if (dist > showAt) {
      setPill((p) => (p === "none" ? "jump" : p));
    }
    if (!s.suppressTopLoad && movingUp && (!s.stick || dist > 1) && st <= TOP_LOAD_THRESHOLD) {
      triggerLoadEarlier();
    }
  };

  /** 统一跳底/发信回底策略：尾条未挂载或距底超 1.5 屏直接切尾窗并同步贴底；近距且尾条已挂载走原生平滑滚动。 */
  const scrollToBottom = (el: HTMLDivElement | null) => {
    if (s.skipRaf !== null) window.cancelAnimationFrame(s.skipRaf);
    if (s.followRaf !== null) window.cancelAnimationFrame(s.followRaf);
    if (s.jumpTimer !== null) window.clearTimeout(s.jumpTimer);
    s.skipRaf = s.followRaf = s.jumpTimer = null;
    if (s.focusKey) setWin((w) => (w.released === s.focusKey ? w : { ...w, released: s.focusKey }));
    setPill("none");
    forgetScrollPosition(optsRef.current.memoryKey);
    if (!el) {
      Object.assign(s, { stick: true, jumping: false, skipPin: false, jumpTarget: 0 });
      return;
    }
    const target = Math.max(0, el.scrollHeight - el.clientHeight);
    const dist = Math.max(0, target - el.scrollTop);
    const curEntries = optsRef.current.entries;
    const tailMounted = curEntries.length === 0 || s.range.end >= curEntries.length - 1;
    const ch = el.clientHeight;
    if (
      !tailMounted ||
      ch <= 0 ||
      dist > ch * 1.5 ||
      dist < NEAR_BOTTOM ||
      typeof el.scrollTo !== "function" ||
      prefersReducedMotion()
    ) {
      Object.assign(s, {
        stick: true,
        jumping: false,
        skipPin: false,
        jumpTarget: 0,
        viewAnchor: null,
      });
      syncWindowTop(el, { force: true });
      pinBottom(el);
      return;
    }
    Object.assign(s, { stick: true, jumping: true, skipPin: false, jumpTarget: target });
    el.scrollTo({ top: target, behavior: "smooth" });
    s.jumpTimer = window.setTimeout(() => {
      s.jumpTimer = null;
      if (scrollRef.current && s.jumping && s.stick) settleJump(scrollRef.current);
    }, 800);
  };

  const followOnSend = () => {
    // 用户主动发出新消息时始终切回底部跟随，避免从长回复开头或上文追问后看不见刚发出的消息与回复。
    Object.assign(s, {
      suppressFollow: false,
      touch: "idle",
      touchX: null,
      touchY: null,
      touchStartTop: null,
      topPullFired: false,
    });
    scrollToBottom(scrollRef.current);
  };

  const jump = () => scrollToBottom(scrollRef.current);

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
      if (spacerChanged || distBottom(box) > 1) pinBottom(box);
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
      const nextRange = outOfBuffer
        ? computeChatWindow(optsRef.current.entries, s.heights, actualTop, winVh, false, null, {
            narrow,
            offsets: getOffsets(),
          })
        : range;
      const rangeDiffers = outOfBuffer && !sameWindowIndices(nextRange, range);
      setWin((w) =>
        w.top === actualTop
          ? rangeDiffers
            ? { ...w, epoch: w.epoch + 1 }
            : w
          : { ...w, top: actualTop },
      );
    }
  };

  const restoreSavedPosition = (
    box: HTMLDivElement,
    area: HTMLDivElement,
    saved: SavedScrollPosition,
  ) => {
    const restoredTop = computeRestoredScrollTop(box, area, saved);
    if (restoredTop === null) {
      forgetScrollPosition(optsRef.current.memoryKey);
      settleJump(box);
      setPill("none");
      return;
    }
    s.stick = false;
    s.jumping = false;
    setProgrammaticScroll(box, restoredTop);
    const distance = box.scrollHeight - box.scrollTop - box.clientHeight;
    s.stick = distance <= BOTTOM_EPSILON;
    s.viewAnchor = s.stick ? null : captureViewportAnchor(box, area);
    const { showAt } = getPillThresholds(box.clientHeight);
    setPill(!s.stick && distance > showAt ? "jump" : "none");
    if (box.scrollTop <= TOP_LOAD_THRESHOLD) suppressTopBriefly();
    syncWindowTop(box);
  };

  const alignByPrependCandidates = (el: HTMLDivElement) => {
    const cands = s.pendingAnchor?.candidates;
    if (!cands || cands.length === 0) return null;
    const prevTop = s.lastScrollTop;
    for (const cand of cands) {
      const candidateAnchor = { key: cand.key, docTop: cand.docTop };
      const res = alignToViewportAnchor(el, flowRef.current, candidateAnchor, prevTop);
      if (res !== null) {
        if (res) {
          s.programmaticTop = Math.abs(el.scrollTop - prevTop) >= 0.5 ? el.scrollTop : null;
          syncMetrics(el);
        }
        return res;
      }
    }
    return null;
  };

  const compensatePrepend = (el: HTMLDivElement, addedCount: number, winVh: number) => {
    const pendingAnchor = s.pendingAnchor;
    if (s.stick && !s.jumping) {
      s.pendingAnchor = null;
      // 贴底态自动补页（canAutoFill）维持钉底，绝不污染 viewAnchor 或压制后续跟底。
      pinBottom(el);
      suppressTopBriefly();
      return;
    }
    const virtualized = optsRef.current.entries.length > CHAT_VIRTUAL_THRESHOLD && winVh > 0;
    const aligned = virtualized
      ? (alignByPrependCandidates(el) ?? (s.viewAnchor ? alignViewport(el) : null))
      : null;
    s.pendingAnchor = null;
    let fallback = 0;
    if (aligned === null) {
      const hasAnchor = Boolean(
        s.viewAnchor || (pendingAnchor && pendingAnchor.candidates.length > 0),
      );
      if (virtualized) {
        if (hasAnchor) {
          const curEntries = optsRef.current.entries;
          for (let i = 0; i < Math.min(addedCount, curEntries.length); i += 1) {
            fallback += estimateEntryHeight(curEntries[i]!);
          }
        }
      } else {
        fallback = computePrependDelta(el, flowRef.current, pendingAnchor, s.lastScrollH);
      }
    }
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
