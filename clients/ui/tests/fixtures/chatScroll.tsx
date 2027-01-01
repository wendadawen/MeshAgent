import { useLayoutEffect } from "react";
import { act, fireEvent } from "@testing-library/react";
import { vi } from "vitest";
import type { Entry } from "../../src/state/types";
import type { ScrollNotificationTarget } from "../../src/views/chat/chatWindow";
import { useChatScroll } from "../../src/views/chat/useChatScroll";

export function makeEntries(count: number): Entry[] {
  return Array.from({ length: count }, (_, i) => ({
    kind: "user" as const,
    key: `e-${i}`,
    ts: 1_700_000_000_000 + i * 1_000,
    text: `第 ${i} 条消息`,
    images: [],
  }));
}

export function Harness(props: {
  entries: Entry[];
  lastSeq: number;
  visible?: boolean;
  connected?: boolean;
  hasMore?: boolean;
  loadingMore?: boolean;
  loadEarlierFailed?: boolean;
  replyStartIndex?: number;
  onLoadEarlier?: () => void;
  firstSeq?: number | null;
  activeMatchKey?: string | null;
  notificationTarget?: ScrollNotificationTarget;
  onApplied?: (id: number) => void;
  onScrollIntoView?: () => void;
  onLayout?: (count: number) => void;
}) {
  const { entries, lastSeq, replyStartIndex, onLoadEarlier } = props;
  const ctrl = useChatScroll({
    entries,
    firstSeq: props.firstSeq !== undefined ? props.firstSeq : entries.length ? 1 : null,
    activeMatchKey: props.activeMatchKey,
    notificationTarget: props.notificationTarget,
    onNotificationTargetApplied: props.onApplied,
    lastSeq,
    loaded: entries.length > 0,
    hasMore: props.hasMore ?? Boolean(onLoadEarlier),
    loadingMore: props.loadingMore ?? false,
    connected: props.connected ?? true,
    loadEarlierFailed: props.loadEarlierFailed ?? false,
    visible: props.visible ?? true,
    onLoadEarlier: onLoadEarlier ?? (() => undefined),
  });
  useLayoutEffect(() => {
    props.onLayout?.(ctrl.flow.current?.querySelectorAll("[data-entry-key]").length ?? 0);
  });
  const visible = entries.slice(ctrl.range.start, ctrl.range.end + 1);
  return (
    <div
      data-testid="scroll"
      data-start={ctrl.range.start}
      data-end={ctrl.range.end}
      data-top-px={ctrl.range.topPx}
      data-away={ctrl.away ? "1" : "0"}
      ref={ctrl.scroll}
      onScroll={ctrl.onScroll}
    >
      <div ref={ctrl.flow}>
        {ctrl.range.topPx > 0 ? <div ref={ctrl.topSpacerRef} /> : null}
        {visible.map((entry, idx) => {
          const absIndex = ctrl.range.start + idx;
          return (
            <div
              key={entry.key}
              ref={(node) => {
                if (node && props.onScrollIntoView) node.scrollIntoView = props.onScrollIntoView;
              }}
              data-entry-key={entry.key}
              data-turn-id={entry.kind === "turn" ? entry.turnId : undefined}
              data-reply-start={replyStartIndex === absIndex ? "true" : undefined}
            >
              {entry.kind === "user" ? entry.text : entry.key}
            </div>
          );
        })}
        {ctrl.range.bottomPx > 0 ? <div ref={ctrl.bottomSpacerRef} /> : null}
      </div>
      <div ref={ctrl.dock}>
        {ctrl.away ? <button onClick={ctrl.jump}>回到底部</button> : null}
        <button data-testid="send" onClick={ctrl.followOnSend}>
          发送并跟随
        </button>
      </div>
    </div>
  );
}

// 以真实挂载条目和 CSS 垫片计算纵坐标；手动驱动帧与尺寸通知，不依赖计时器。
export function createGeometry(clientHeight = 600) {
  const heights = new Map<string, number>();
  const observers = new Set<() => void>();
  const frames = new Map<number, FrameRequestCallback>();
  let id = 0;
  vi.stubGlobal("requestAnimationFrame", (fn: FrameRequestCallback) => {
    frames.set(++id, fn);
    return id;
  });
  vi.stubGlobal("cancelAnimationFrame", (n: number) => frames.delete(n));
  vi.stubGlobal(
    "ResizeObserver",
    class {
      constructor(private readonly notify: () => void) {
        observers.add(notify);
      }
      observe() {}
      unobserve() {}
      disconnect() {
        observers.delete(this.notify);
      }
    },
  );
  const heightOf = (node: Element) => {
    const key = node.getAttribute("data-entry-key");
    if (key) return heights.get(key) ?? 160;
    return node instanceof HTMLElement ? parseFloat(node.style.getPropertyValue("--v-h")) || 0 : 0;
  };
  vi.spyOn(Element.prototype, "clientHeight", "get").mockImplementation(function (this: Element) {
    return this.getAttribute("data-testid") === "scroll" ? clientHeight : heightOf(this);
  });
  vi.spyOn(Element.prototype, "scrollHeight", "get").mockImplementation(function (this: Element) {
    const flow = this.firstElementChild;
    return flow ? Array.from(flow.children).reduce((n, el) => n + heightOf(el), 0) : 0;
  });
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (
    this: HTMLElement,
  ) {
    const box = this.closest<HTMLElement>('[data-testid="scroll"]');
    if (!box || this === box) return new DOMRect(0, 0, 400, clientHeight);
    let top = -box.scrollTop;
    for (let prev = this.previousElementSibling; prev; prev = prev.previousElementSibling) {
      top += heightOf(prev);
    }
    return new DOMRect(0, top, 400, heightOf(this));
  });
  const flush = () =>
    act(() => {
      const pending = [...frames.values()];
      frames.clear();
      for (const fn of pending) fn(0);
    });
  const scrollTo = (box: HTMLElement, top: number) => {
    box.scrollTop = top;
    fireEvent.scroll(box);
    flush();
  };
  const setHeight = (key: string, h: number, notify = true) => {
    heights.set(key, h);
    if (notify) {
      act(() => {
        for (const fn of [...observers]) fn();
      });
    }
  };
  const topVisible = (box: HTMLElement) => {
    const hit = Array.from(box.querySelectorAll<HTMLElement>("[data-entry-key]")).find(
      (el) => el.getBoundingClientRect().bottom > 1,
    );
    return hit ? { key: hit.dataset.entryKey, top: hit.getBoundingClientRect().top } : null;
  };
  const visible = (box: HTMLElement) =>
    Array.from(box.querySelectorAll<HTMLElement>("[data-entry-key]"))
      .filter((el) => {
        const rect = el.getBoundingClientRect();
        return rect.bottom > 0 && rect.top < box.clientHeight;
      })
      .map((el) => el.dataset.entryKey);
  return { flush, scrollTo, setHeight, topVisible, visible };
}
