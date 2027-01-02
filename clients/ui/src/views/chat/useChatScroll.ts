// 对话滚动：唯一状态是「是否跟随底部」。
// 跟随时由这里贴底；阅读时不碰 scrollTop，上方高度变化全部交给浏览器自带的滚动锚定。

import { useCallback, useEffect, useLayoutEffect, useReducer, useRef, useState } from "react";
import { CHAT_TOGGLE_EVENT, type ChatToggleDetail } from "../../components/chatToggle";
import type { Entry } from "../../state/types";
import {
  findNotificationEntry,
  scrollToMatch,
  scrollToNotification,
  type ScrollNotificationTarget,
} from "./chatTarget";
import {
  applyPosition,
  capturePosition,
  entryNodes,
  locateEntry,
  MOUNT_ALL,
  pickRange,
  sumHeights,
  type ReadingPosition,
} from "./chatWindow";

interface ChatScrollOptions {
  entries: readonly Entry[];
  firstSeq: number | null;
  lastSeq: number;
  loaded: boolean;
  hasMore: boolean;
  loadingMore: boolean;
  loadEarlierFailed: boolean;
  connected: boolean;
  /** 离开会话时按此键记住阅读位置。 */
  memoryKey: string;
  activeMatchKey: string | null;
  activeMatchPartId: string | null;
  activeMatchQuery: string;
  searchNavTick: number;
  notificationTarget: ScrollNotificationTarget | null;
  onLoadEarlier: () => void;
  onNotificationTargetApplied: (id: number) => void;
}

type Pill = "none" | "jump" | "fresh";
/** 按消息记录挂载区间，前插旧页时已挂载的节点不动；end 为 null 表示一直挂到末尾。 */
type MountedWindow = { start: string; end: string | null };

const AT_BOTTOM = 2;
/** 离底部只差这么多时，展开小块内容和发送消息都当作仍在底部。 */
const NEAR_BOTTOM = 90;
/** 展开后内容与可视区边缘保留的距离。 */
const REVEAL_GAP = 24;
/** 可视区上下各挂载的屏数，以及剩余不足多少屏时重新取窗。 */
const OVERSCAN = 2;
const REFILL = 1;
/** 距顶不足多少屏时提前加载更早的消息。 */
const LOAD_AHEAD = 1.5;
/** 首次渲染还量不到容器时的视口高度。 */
const DEFAULT_VIEW = 900;

const positions = new Map<string, ReadingPosition>();

const maxTop = (el: HTMLElement) => el.scrollHeight - el.clientHeight;
const scrolls = (el: HTMLElement) =>
  el.scrollHeight > el.clientHeight && /auto|scroll/.test(getComputedStyle(el).overflowY);

/** 让浏览器丢掉现有的滚动锚点，下次布局时重新挑。 */
function reanchor(flow: HTMLElement) {
  flow.toggleAttribute("data-reanchor", true);
  void flow.offsetHeight;
  flow.removeAttribute("data-reanchor");
}

/** scrollTop 变大而记下的消息在屏幕上没跟着动：是浏览器在补偿上方高度，不是人滚的。 */
function compensated(box: HTMLElement, reading: ReturnType<typeof capturePosition>, by: number) {
  if (!reading?.node.isConnected) return false;
  const viewTop = box.getBoundingClientRect().top;
  const { top, bottom } = reading.node.getBoundingClientRect();
  const moved = Math.min(
    Math.abs(top - viewTop - reading.at.top),
    Math.abs(bottom - viewTop - reading.at.bottom),
  );
  return moved < by / 2;
}

/** 起点到滚动容器之间，能纵向滚动的内层容器（由内到外）。 */
function innerScrollers(from: EventTarget | null, box: HTMLElement): HTMLElement[] {
  const found: HTMLElement[] = [];
  let node = from instanceof Element ? from : null;
  for (; node && node !== box; node = node.parentElement) {
    if (node instanceof HTMLElement && scrolls(node)) found.push(node);
  }
  return found;
}

/** 内层容器自己还能往上滚，或不把滚动传给外层。 */
const keepsWheelUp = (el: HTMLElement) =>
  el.scrollTop > 0 || getComputedStyle(el).overscrollBehaviorY !== "auto";

/** 展开后露出内容，但不把按钮顶出去；收起后按钮落在可视区上方时拉回来。 */
function reveal(box: HTMLElement, { trigger, container }: ChatToggleDetail, oldHeight: number) {
  const anchor = trigger.isConnected ? trigger : container;
  const expanded =
    (trigger instanceof HTMLDetailsElement && trigger.open) ||
    trigger.getAttribute("aria-expanded") === "true" ||
    container.getBoundingClientRect().height > oldHeight + 1;
  let bottom = Infinity;
  for (const scroller of [...innerScrollers(anchor.parentElement, box), box]) {
    const view = scroller.getBoundingClientRect();
    const above = anchor.getBoundingClientRect().top - view.top - REVEAL_GAP;
    const hidden =
      Math.min(bottom, container.getBoundingClientRect().bottom) - view.bottom + REVEAL_GAP;
    if (above < 0) scroller.scrollTop += above;
    else if (expanded && hidden > 0) scroller.scrollTop += Math.min(above, hidden);
    bottom = scroller.getBoundingClientRect().bottom;
  }
}

/** 尾部是否有用户看得见的新内容；只更新用量等元数据时 parts 引用不变。 */
const tailContent = (entries: readonly Entry[]) => {
  const tail = entries.at(-1);
  return tail?.kind === "turn" ? tail.parts : tail;
};

export function useChatScroll(options: ChatScrollOptions) {
  const { entries, firstSeq, lastSeq, memoryKey } = options;
  const scroll = useRef<HTMLDivElement>(null);
  const flow = useRef<HTMLDivElement>(null);
  const topSpacerRef = useRef<HTMLDivElement>(null);
  const bottomSpacerRef = useRef<HTMLDivElement>(null);
  const opts = useRef(options);
  opts.current = options;

  const follow = useRef(true);
  const heights = useRef(new Map<string, number>()).current;
  const lastTop = useRef(0);
  const lastMax = useRef(0);
  /** 待恢复的位置：切回会话时取记忆，时间线被清空重来时取清空前的位置。 */
  const pending = useRef<ReadingPosition | null | undefined>(undefined);
  if (pending.current === undefined) {
    pending.current = options.notificationTarget ? null : (positions.get(memoryKey) ?? null);
  }
  const reading = useRef<ReturnType<typeof capturePosition>>(null);
  const opened = useRef(false);
  const [win, setWin] = useState<MountedWindow | null>(null);
  const [, remount] = useReducer((n: number) => n + 1, 0);
  const [pill, setPill] = useState<Pill>("none");

  const view = scroll.current?.clientHeight || DEFAULT_VIEW;
  const last = entries.length - 1;
  const around = (index: number) => {
    const y = sumHeights(entries, heights, 0, index);
    return pickRange(entries, heights, y - view * OVERSCAN, y + view * (1 + OVERSCAN));
  };
  const resolveRange = () => {
    if (entries.length <= MOUNT_ALL) return { start: 0, end: last };
    if (!opened.current && pending.current) {
      const at = locateEntry(entries, pending.current.key);
      if (at >= 0) return around(at);
    }
    if (win) {
      const start = locateEntry(entries, win.start);
      const end = win.end === null ? last : locateEntry(entries, win.end);
      if (start >= 0 && end >= start) return { start, end };
    }
    const total = sumHeights(entries, heights, 0, entries.length);
    return pickRange(entries, heights, total - view * (1 + OVERSCAN), Infinity);
  };
  const { start, end } = resolveRange();
  const range = {
    start,
    end,
    topPx: sumHeights(entries, heights, 0, start),
    bottomPx: sumHeights(entries, heights, end + 1, entries.length),
  };
  const rangeRef = useRef(range);
  rangeRef.current = range;

  const mountRange = useCallback((next: { start: number; end: number }) => {
    const list = opts.current.entries;
    const startKey = list[next.start]?.key;
    if (!startKey) return;
    const endKey = next.end >= list.length - 1 ? null : list[next.end]!.key;
    setWin((w) =>
      w?.start === startKey && w.end === endKey ? w : { start: startKey, end: endKey },
    );
  }, []);

  const setFollow = useCallback(
    (next: boolean) => {
      scroll.current?.toggleAttribute("data-follow", next);
      if (follow.current === next) return;
      follow.current = next;
      if (next) {
        setWin(null);
        setPill("none");
      } else mountRange(rangeRef.current);
    },
    [mountRange],
  );

  const pin = useCallback((el: HTMLElement) => {
    el.scrollTop = maxTop(el);
    lastTop.current = el.scrollTop;
    lastMax.current = maxTop(el);
  }, []);

  /** 到没到底以用户上一帧看到的为准，这一刻刚长出来的内容不算。 */
  const atBottom = useCallback(
    (el: HTMLElement) => el.scrollTop >= Math.min(maxTop(el), lastMax.current) - AT_BOTTOM,
    [],
  );

  const loadAhead = useCallback((el: HTMLElement) => {
    const o = opts.current;
    if (!o.loaded || !o.hasMore || o.loadingMore || o.loadEarlierFailed || !o.connected) return;
    const near = follow.current ? AT_BOTTOM : el.clientHeight * LOAD_AHEAD;
    if (el.clientHeight > 0 && el.scrollTop <= near) o.onLoadEarlier();
  }, []);

  /** 挂载区间快露边时以可视区为中心重新取窗，并记下当前读到哪里。 */
  const updateWindow = useCallback(
    (el: HTMLElement) => {
      const list = opts.current.entries;
      if (!opened.current || el.clientHeight === 0) return;
      if (!follow.current) reading.current = capturePosition(el, flow.current);
      if (list.length <= MOUNT_ALL) return;
      const nodes = entryNodes(flow.current);
      const box = el.getBoundingClientRect();
      const slack = el.clientHeight * REFILL;
      const { start: from, end: to } = rangeRef.current;
      const top = nodes[0]?.getBoundingClientRect().top ?? Infinity;
      const bottom = nodes.at(-1)?.getBoundingClientRect().bottom ?? -Infinity;
      const short =
        (from > 0 && top > box.top - slack) ||
        (to < list.length - 1 && bottom < box.bottom + slack);
      const long = bottom - top > el.clientHeight * (3 + 2 * OVERSCAN) && nodes.length > MOUNT_ALL;
      if (!short && !long) return;
      if (follow.current) {
        if (short) remount();
        return;
      }
      const at = el.scrollTop;
      const ch = el.clientHeight;
      mountRange(pickRange(list, heights, at - ch * OVERSCAN, at + ch * (1 + OVERSCAN)));
    },
    [heights, mountRange],
  );

  const showPill = useCallback((el: HTMLElement) => {
    if (follow.current || maxTop(el) - el.scrollTop <= el.clientHeight * 0.3) return;
    setPill((p) => (p === "none" ? "jump" : p));
  }, []);

  /** 位置变了之后统一更新：回底按钮、挂载区间、提前加载。 */
  const refresh = useCallback(
    (el: HTMLElement) => {
      lastTop.current = el.scrollTop;
      lastMax.current = maxTop(el);
      showPill(el);
      updateWindow(el);
      loadAhead(el);
    },
    [loadAhead, showPill, updateWindow],
  );

  /** 内容或视口尺寸变化，在绘制之前回调。 */
  const settle = useCallback(() => {
    const el = scroll.current;
    if (!el || el.clientHeight === 0) return;
    for (const node of entryNodes(flow.current)) {
      heights.set(node.dataset.entryKey!, node.getBoundingClientRect().height);
    }
    if (follow.current) pin(el);
    refresh(el);
  }, [heights, pin, refresh]);

  const onScroll = useCallback(() => {
    const el = scroll.current;
    if (!el) return;
    const top = el.scrollTop;
    if (follow.current) {
      // 内容变矮被夹回来时仍然在底部；往上移了又不在底部，只能是人滚的。
      if (top >= lastTop.current - 1 || atBottom(el)) return;
      setFollow(false);
    } else if (
      top > lastTop.current &&
      atBottom(el) &&
      !compensated(el, reading.current, top - lastTop.current)
    ) {
      setFollow(true);
    }
    refresh(el);
  }, [atBottom, refresh, setFollow]);

  useLayoutEffect(() => {
    topSpacerRef.current?.style.setProperty("--v-h", `${range.topPx}px`);
    bottomSpacerRef.current?.style.setProperty("--v-h", `${range.bottomPx}px`);
  }, [range.topPx, range.bottomPx]);

  // 视口整个落在占位垫片里时（拖滚动条、快速甩动），浏览器把锚点挂在外层容器上，下次滚动前不再重挑，
  // 之后上方变高就整屏跳走。消息一挂上就让它重挑。
  useLayoutEffect(() => {
    const el = scroll.current;
    if (!el || !flow.current || follow.current || reading.current) return;
    reading.current = capturePosition(el, flow.current);
    if (reading.current) reanchor(flow.current);
  }, [range.start, range.end]);

  // 每次提交后立刻贴底，绘制前不会露出离底的一帧，也不会把内容变矮误认成人在上滚。
  useLayoutEffect(() => {
    if (follow.current && opened.current && scroll.current) pin(scroll.current);
  });

  // 首次有内容时恢复阅读位置，没有记录就落底；时间线被清空重来时同样处理。
  useLayoutEffect(() => {
    const el = scroll.current;
    if (!el) return;
    if (entries.length === 0) {
      if (opened.current) {
        pending.current = follow.current ? null : (reading.current?.at ?? null);
      }
      opened.current = false;
      return;
    }
    if (opened.current) return;
    opened.current = true;
    const saved = pending.current;
    const key = saved ? entries[locateEntry(entries, saved.key)]?.key : undefined;
    pending.current = null;
    const restored = Boolean(saved && key && applyPosition(el, flow.current, key, saved, "top"));
    setFollow(!restored);
    if (restored) mountRange(rangeRef.current);
    settle();
  }, [entries, mountRange, setFollow, settle]);

  // 浏览器锚定管不到的情况：停在最顶端时前插、正在读的消息换了节点，按消息放回原处；
  // 正在读的执行步骤随回合结束收起，则停到这条回答的开头。
  const prevFirst = useRef(firstSeq);
  useLayoutEffect(() => {
    const el = scroll.current;
    const prepended =
      firstSeq !== null && prevFirst.current !== null && firstSeq < prevFirst.current;
    prevFirst.current = firstSeq;
    const now = reading.current;
    if (!el || !now || follow.current || !opened.current) return;
    if (now.node.isConnected && now.block && !now.block.isConnected) {
      el.scrollTop +=
        now.node.getBoundingClientRect().top - el.getBoundingClientRect().top - REVEAL_GAP;
      refresh(el);
      return;
    }
    if (now.node.isConnected && !(prepended && el.scrollTop === 0)) return;
    const key = entries[locateEntry(entries, now.at.key)]?.key;
    const edge = prepended ? "bottom" : "top";
    if (key && applyPosition(el, flow.current, key, now.at, edge)) refresh(el);
  }, [entries, firstSeq, refresh]);

  // 跳进还没挂载的区域时，滚动那一刻量到的只是占位；挂载出来后补记读到哪里。
  useLayoutEffect(() => {
    const el = scroll.current;
    if (el && opened.current && !follow.current) {
      reading.current = capturePosition(el, flow.current);
    }
  }, [start, end]);

  // 搜索与通知定位：先把目标挂载出来，再滚过去，随后进入阅读。
  const { notificationTarget, activeMatchKey } = options;
  const search = activeMatchKey
    ? `${activeMatchKey}:${options.activeMatchPartId ?? ""}:${options.searchNavTick}`
    : null;
  const appliedSearch = useRef<string | null>(null);
  const appliedNotice = useRef<number | null>(null);
  useLayoutEffect(() => {
    const el = scroll.current;
    const area = flow.current;
    if (!search) appliedSearch.current = null;
    if (!el || !area || !opened.current) return;
    const notice =
      notificationTarget && appliedNotice.current !== notificationTarget.id
        ? notificationTarget
        : null;
    if (!notice && (!search || appliedSearch.current === search)) return;
    const index = notice
      ? findNotificationEntry(entries, notice)
      : entries.findIndex((e) => e.key === activeMatchKey);
    if (index < 0 && !(notice && options.loaded)) return;
    if (index >= 0 && (index < start || index > end)) {
      setFollow(false);
      mountRange(around(index));
      return;
    }
    appliedSearch.current = search;
    if (!notice) {
      setFollow(false);
      scrollToMatch(el, area, activeMatchKey!, options.activeMatchQuery);
    } else {
      appliedNotice.current = notice.id;
      const found = scrollToNotification(el, area, notice);
      setFollow(!found || maxTop(el) - el.scrollTop <= AT_BOTTOM);
      if (follow.current) pin(el);
      options.onNotificationTargetApplied(notice.id);
    }
    refresh(el);
  }, [search, notificationTarget, entries, start, end, options.loaded]);

  const prevTail = useRef({ lastSeq, content: tailContent(entries) });
  useEffect(() => {
    const content = tailContent(entries);
    const prev = prevTail.current;
    prevTail.current = { lastSeq, content };
    if (!follow.current && prev.lastSeq > 0 && lastSeq > prev.lastSeq && content !== prev.content)
      setPill("fresh");
  }, [entries, lastSeq]);

  // 上一页到达、连上 Hub 后内容仍不够时继续加载。
  useEffect(() => {
    if (scroll.current && opened.current) loadAhead(scroll.current);
  }, [
    firstSeq,
    entries.length,
    options.loaded,
    options.hasMore,
    options.loadingMore,
    options.loadEarlierFailed,
    options.connected,
    loadAhead,
  ]);

  useEffect(() => {
    const el = scroll.current;
    if (!el || !flow.current) return;
    const observer = new ResizeObserver(settle);
    observer.observe(el);
    observer.observe(flow.current);
    // 滚轮有平滑动画，要在它开始移动之前就停止贴底，否则第一格会被吃掉。
    const onWheel = (e: WheelEvent) => {
      if (e.ctrlKey || Math.abs(e.deltaY) <= Math.abs(e.deltaX)) return;
      if (e.deltaY > 0) {
        if (atBottom(el)) setFollow(true);
      } else if (
        e.deltaY <= -4 &&
        el.scrollTop > 0 &&
        !innerScrollers(e.target, el).some(keepsWheelUp)
      ) {
        setFollow(false);
      }
    };
    let frame = 0;
    const onToggle = (e: Event) => {
      const { detail } = e as CustomEvent<ChatToggleDetail>;
      const height = detail.container.getBoundingClientRect().height;
      const wasFollowing = follow.current;
      setFollow(false);
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        reveal(el, detail, height);
        // 原本在底部、展开的内容又差不多到底时继续跟随，前提是不把按钮顶出去。
        const rest = maxTop(el) - el.scrollTop;
        const room = detail.trigger.getBoundingClientRect().top - el.getBoundingClientRect().top;
        if (rest <= AT_BOTTOM || (wasFollowing && rest <= NEAR_BOTTOM && rest <= room)) {
          setFollow(true);
          pin(el);
        }
        refresh(el);
      });
    };
    el.addEventListener("wheel", onWheel, { passive: true });
    el.addEventListener(CHAT_TOGGLE_EVENT, onToggle);
    return () => {
      observer.disconnect();
      cancelAnimationFrame(frame);
      el.removeEventListener("wheel", onWheel);
      el.removeEventListener(CHAT_TOGGLE_EVENT, onToggle);
    };
  }, [atBottom, pin, refresh, setFollow, settle]);

  useLayoutEffect(
    () => () => {
      const at = opened.current ? !follow.current && reading.current?.at : pending.current;
      if (at) positions.set(opts.current.memoryKey, at);
      else positions.delete(opts.current.memoryKey);
    },
    [],
  );

  const jump = useCallback(() => {
    setFollow(true);
    if (scroll.current) pin(scroll.current);
  }, [pin, setFollow]);

  /** 发出消息：本来就在底部就继续跟随；在上面看时原地不动，只给回到底部的提示。 */
  const onSent = useCallback(() => {
    const el = scroll.current;
    if (!el || follow.current) return;
    if (maxTop(el) - el.scrollTop <= NEAR_BOTTOM) jump();
    else setPill((p) => (p === "none" ? "jump" : p));
  }, [jump]);

  return {
    scroll,
    flow,
    topSpacerRef,
    bottomSpacerRef,
    range,
    away: pill !== "none",
    fresh: pill === "fresh",
    onScroll,
    jump,
    onSent,
  };
}
