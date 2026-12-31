// 置顶会话拖拽重排容器：支持抓手即刻拖动、桌面整行拖动、移动端长按拖动与键盘上下微调。

import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
} from "react";
import { Icon } from "../../components/Icon";
import type { Session } from "../../state/types";
import styles from "./SessionList.module.css";

const MOUSE_DRAG_THRESHOLD = 5;
const HANDLE_DRAG_THRESHOLD = 3;
const TOUCH_SCROLL_CANCEL_PX = 8;
const TOUCH_HOLD_MS = 230;
const SUPPRESS_CLICK_MS = 260;

interface DragMetrics {
  index: number;
  startY: number;
  minDy: number;
  maxDy: number;
  step: number;
  centers: number[];
}

interface ActiveDrag {
  id: string;
  fromIndex: number;
  overIndex: number;
}

/** 根据被拖拽条目的目标中心点位置，计算落点槽位索引。 */
export function resolveDropIndex(
  fromIndex: number,
  dy: number,
  centers: readonly number[],
): number {
  const origin = centers[fromIndex];
  if (origin === undefined || centers.length <= 1) return fromIndex;
  const current = origin + dy;
  let next = fromIndex;
  if (dy > 0) {
    for (let i = fromIndex + 1; i < centers.length; i += 1) {
      if (current >= centers[i]!) next = i;
    }
  } else if (dy < 0) {
    for (let i = fromIndex - 1; i >= 0; i -= 1) {
      if (current <= centers[i]!) next = i;
    }
  }
  return next;
}

/** 按起止索引重排 ID 数组（纯函数，不修改原数组）。 */
export function moveItem(ids: readonly string[], fromIndex: number, toIndex: number): string[] {
  if (
    fromIndex === toIndex ||
    fromIndex < 0 ||
    toIndex < 0 ||
    fromIndex >= ids.length ||
    toIndex >= ids.length
  ) {
    return [...ids];
  }
  const next = [...ids];
  const [moved] = next.splice(fromIndex, 1);
  if (moved !== undefined) next.splice(toIndex, 0, moved);
  return next;
}

export function PinnedList(props: {
  items: readonly Session[];
  enabled: boolean;
  renderItem: (session: Session) => ReactNode;
  onReorder: (sessionIds: string[]) => void;
}) {
  const { items, enabled, renderItem, onReorder } = props;
  const hasReorderSlot = items.length >= 2;
  const canDrag = enabled && hasReorderSlot;
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const onReorderRef = useRef(onReorder);
  onReorderRef.current = onReorder;
  const canDragRef = useRef(canDrag);
  canDragRef.current = canDrag;

  const listRef = useRef<HTMLDivElement | null>(null);
  const itemRefs = useRef(new Map<string, HTMLDivElement>());
  const [drag, setDrag] = useState<ActiveDrag | null>(null);
  const dragRef = useRef<ActiveDrag | null>(null);
  dragRef.current = drag;

  const suppressClickUntilRef = useRef(0);
  const detachListenersRef = useRef<(() => void) | null>(null);
  const sessionRef = useRef<{
    id: string;
    pointerId: number;
    pointerType: string;
    fromHandle: boolean;
    startX: number;
    startY: number;
    active: boolean;
    metrics: DragMetrics | null;
    holdTimer: number | null;
    captureEl: HTMLElement | null;
  } | null>(null);

  const clearHoldTimer = useCallback(() => {
    const cur = sessionRef.current;
    if (cur && cur.holdTimer !== null) {
      window.clearTimeout(cur.holdTimer);
      cur.holdTimer = null;
    }
  }, []);

  const detachWindowListeners = useCallback(() => {
    const cleanup = detachListenersRef.current;
    detachListenersRef.current = null;
    cleanup?.();
  }, []);

  const measure = useCallback((index: number, startY: number): DragMetrics | null => {
    const curItems = itemsRef.current;
    const tops: number[] = [];
    const heights: number[] = [];
    for (const item of curItems) {
      const node = itemRefs.current.get(item.id);
      if (!node) return null;
      const rect = node.getBoundingClientRect();
      tops.push(rect.top);
      heights.push(rect.height);
    }
    const centers = tops.map((t, i) => t + heights[i]! / 2);
    const step =
      tops.length >= 2 ? Math.max(24, Math.round(tops[1]! - tops[0]!)) : Math.max(32, heights[0]!);
    const firstTop = tops[0]!;
    const lastBottom = tops[tops.length - 1]! + heights[heights.length - 1]!;
    const myTop = tops[index]!;
    const myHeight = heights[index]!;
    return {
      index,
      startY,
      minDy: firstTop - myTop,
      maxDy: lastBottom - myHeight - myTop,
      step,
      centers,
    };
  }, []);

  const finishDrag = useCallback(
    (commit: boolean) => {
      detachWindowListeners();
      clearHoldTimer();
      const s = sessionRef.current;
      sessionRef.current = null;
      if (s?.captureEl) {
        try {
          if (s.captureEl.hasPointerCapture(s.pointerId)) {
            s.captureEl.releasePointerCapture(s.pointerId);
          }
        } catch {
          // 忽略浏览器已自动释放指针捕获的异常。
        }
      }
      const node = s ? itemRefs.current.get(s.id) : undefined;
      if (node) node.style.removeProperty("--drag-y");
      const activeDrag = dragRef.current;
      dragRef.current = null;
      if (s?.active || activeDrag) {
        suppressClickUntilRef.current = Date.now() + SUPPRESS_CLICK_MS;
      }
      setDrag(null);
      if (commit && activeDrag && activeDrag.fromIndex !== activeDrag.overIndex) {
        const curIds = itemsRef.current.map((x) => x.id);
        if (curIds[activeDrag.fromIndex] === activeDrag.id) {
          onReorderRef.current(moveItem(curIds, activeDrag.fromIndex, activeDrag.overIndex));
        }
      }
    },
    [clearHoldTimer, detachWindowListeners],
  );

  const activateDrag = useCallback(
    (index: number) => {
      const s = sessionRef.current;
      if (!s || s.active || !canDragRef.current) return;
      const metrics = measure(index, s.startY);
      if (!metrics) return;
      s.active = true;
      s.metrics = metrics;
      listRef.current?.style.setProperty("--pin-step", `${metrics.step}px`);
      const node = itemRefs.current.get(s.id);
      if (node) node.style.setProperty("--drag-y", "0px");
      try {
        s.captureEl?.setPointerCapture(s.pointerId);
      } catch {
        // 某些触摸环境中目标节点不可捕获时回落到窗口事件。
      }
      if (s.pointerType === "touch" && typeof navigator !== "undefined" && "vibrate" in navigator) {
        try {
          navigator.vibrate(10);
        } catch {
          // 无震动权限时静默忽略。
        }
      }
      const next: ActiveDrag = { id: s.id, fromIndex: index, overIndex: index };
      dragRef.current = next;
      setDrag(next);
    },
    [measure],
  );

  // 仅在 pointerdown 触发拖拽会话后按需挂载非 passive 监听，避免移动端正常滚动常驻阻塞主线程。
  const attachWindowListeners = useCallback(() => {
    detachWindowListeners();
    const onMove = (e: PointerEvent) => {
      const s = sessionRef.current;
      if (!s || e.pointerId !== s.pointerId) return;
      const dx = e.clientX - s.startX;
      const dy = e.clientY - s.startY;

      if (!s.active) {
        if (s.fromHandle) {
          if (Math.hypot(dx, dy) >= HANDLE_DRAG_THRESHOLD) {
            const idx = itemsRef.current.findIndex((x) => x.id === s.id);
            if (idx >= 0) activateDrag(idx);
          }
        } else if (s.pointerType === "touch") {
          if (Math.hypot(dx, dy) > TOUCH_SCROLL_CANCEL_PX) {
            finishDrag(false);
          }
        } else if (Math.abs(dy) >= MOUSE_DRAG_THRESHOLD) {
          const idx = itemsRef.current.findIndex((x) => x.id === s.id);
          if (idx >= 0) activateDrag(idx);
        }
      }

      if (!s.active || !s.metrics) return;
      if (e.cancelable) e.preventDefault();
      const clampedDy = Math.max(s.metrics.minDy, Math.min(s.metrics.maxDy, dy));
      const node = itemRefs.current.get(s.id);
      if (node) node.style.setProperty("--drag-y", `${Math.round(clampedDy)}px`);
      const nextOver = resolveDropIndex(s.metrics.index, clampedDy, s.metrics.centers);
      if (dragRef.current && dragRef.current.overIndex !== nextOver) {
        const next: ActiveDrag = { id: s.id, fromIndex: s.metrics.index, overIndex: nextOver };
        dragRef.current = next;
        setDrag(next);
      }
    };

    const onUp = (e: PointerEvent) => {
      const s = sessionRef.current;
      if (!s || e.pointerId !== s.pointerId) return;
      finishDrag(true);
    };

    const onCancel = (e: PointerEvent) => {
      const s = sessionRef.current;
      if (!s || e.pointerId !== s.pointerId) return;
      finishDrag(false);
    };

    const onTouchMove = (e: TouchEvent) => {
      if (sessionRef.current?.active && e.cancelable) e.preventDefault();
    };

    const onBlur = () => {
      if (sessionRef.current || dragRef.current) finishDrag(false);
    };

    window.addEventListener("pointermove", onMove, { passive: false });
    window.addEventListener("touchmove", onTouchMove, { passive: false });
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onCancel);
    window.addEventListener("blur", onBlur);
    detachListenersRef.current = () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("touchmove", onTouchMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onCancel);
      window.removeEventListener("blur", onBlur);
    };
  }, [activateDrag, detachWindowListeners, finishDrag]);

  const itemsSignature = items.map((x) => x.id).join("\0");
  // 拖拽中途列表长度/顺序变化或拖拽权限失效时立刻中止，避免按过期索引错排提交。
  useEffect(() => {
    if (sessionRef.current || dragRef.current) {
      finishDrag(false);
    }
  }, [itemsSignature, canDrag, finishDrag]);

  useEffect(() => () => finishDrag(false), [finishDrag]);

  const handlePointerDown = (
    e: ReactPointerEvent<HTMLElement>,
    session: Session,
    index: number,
    fromHandle: boolean,
  ) => {
    if (!canDrag || e.button > 0) return;
    if (!fromHandle) {
      const target = e.target as HTMLElement | null;
      // 点击右侧操作按钮（置顶/归档/更多菜单）时不触发行拖拽。
      if (target?.closest('[aria-haspopup], [data-menu-open], [role="menu"]')) return;
      const btn = target?.closest("button");
      if (btn && !btn.hasAttribute("data-row-main")) return;
    }
    if (fromHandle) e.stopPropagation();

    finishDrag(false);
    sessionRef.current = {
      id: session.id,
      pointerId: e.pointerId,
      pointerType: e.pointerType,
      fromHandle,
      startX: e.clientX,
      startY: e.clientY,
      active: false,
      metrics: null,
      holdTimer: null,
      captureEl: e.currentTarget,
    };
    attachWindowListeners();

    if (!fromHandle && e.pointerType === "touch") {
      sessionRef.current.holdTimer = window.setTimeout(() => {
        activateDrag(index);
      }, TOUCH_HOLD_MS);
    }
  };

  const handleKeyReorder = (e: KeyboardEvent<HTMLButtonElement>, index: number) => {
    if (!canDrag) return;
    if (e.key === "ArrowUp" && index > 0) {
      e.preventDefault();
      onReorder(
        moveItem(
          items.map((x) => x.id),
          index,
          index - 1,
        ),
      );
    } else if (e.key === "ArrowDown" && index < items.length - 1) {
      e.preventDefault();
      onReorder(
        moveItem(
          items.map((x) => x.id),
          index,
          index + 1,
        ),
      );
    }
  };

  return (
    <div
      ref={listRef}
      className={styles.list}
      onClickCapture={(e) => {
        // 豁免键盘激活（Enter/Space 触发 detail === 0），防止拖拽后误吞键盘操作。
        if (e.detail === 0) return;
        if (Date.now() < suppressClickUntilRef.current) {
          e.preventDefault();
          e.stopPropagation();
        }
      }}
    >
      {items.map((session, index) => {
        const isDragging = drag?.id === session.id;
        let shift: "up" | "down" | undefined;
        if (drag && !isDragging) {
          if (
            drag.fromIndex < drag.overIndex &&
            index > drag.fromIndex &&
            index <= drag.overIndex
          ) {
            shift = "up";
          } else if (
            drag.fromIndex > drag.overIndex &&
            index >= drag.overIndex &&
            index < drag.fromIndex
          ) {
            shift = "down";
          }
        }
        const itemCls = [
          styles.item,
          hasReorderSlot ? styles.itemDraggable : "",
          isDragging ? styles.dragging : "",
        ]
          .filter(Boolean)
          .join(" ");

        return (
          <div
            key={session.id}
            ref={(el) => {
              if (el) itemRefs.current.set(session.id, el);
              else itemRefs.current.delete(session.id);
            }}
            className={itemCls}
            data-pin-id={session.id}
            data-shift={shift}
            onPointerDown={canDrag ? (e) => handlePointerDown(e, session, index, false) : undefined}
          >
            {hasReorderSlot ? (
              <button
                type="button"
                className={styles.handle}
                data-pin-handle={session.id}
                disabled={!canDrag}
                aria-label={`拖动排序 ${session.title || "未命名会话"}`}
                title="拖动调整置顶顺序（或按上下键）"
                onPointerDown={
                  canDrag ? (e) => handlePointerDown(e, session, index, true) : undefined
                }
                onKeyDown={canDrag ? (e) => handleKeyReorder(e, index) : undefined}
              >
                <Icon name="grip" size={14} />
              </button>
            ) : null}
            {renderItem(session)}
          </div>
        );
      })}
    </div>
  );
}
