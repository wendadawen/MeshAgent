// 滑动导航：手机横滑跟手切页、会话行左滑露出操作；Mac 触控板双指横滑后退与前进。

import { useEffect, type RefObject } from "react";
import { flushSync } from "react-dom";
import { tapFeedback } from "../components/haptics";
import { hasBlockingOverlay, isEditableTarget } from "../components/keys";
import { dispatchBack, dispatchViewBack, hasInnerBack } from "../state/back";
import { sessionById } from "../state/sessionIndex";
import { stepTrail } from "../state/sessionTrail";
import { useMesh } from "../state/store";
import { openPanelBehind, togglePanel } from "../state/ui";
import { LONG_PRESS_MS } from "./PressMenu";

/** 手指走出这么远才判断方向。 */
const SLOP_PX = 10;
/** 按住这么久才动的是长按，归拖动排序和选字；略短于长按阈值，两者不会同时生效。 */
const HOLD_MS = LONG_PRESS_MS - 50;
/** 慢滑要过页宽的这一比例才算数，快甩看速度。 */
const COMMIT_RATIO = 0.35;
const FLICK_PX_PER_MS = 0.35;
const FLICK_MIN_PX = 24;
/** 页内返回没有相邻页可露出，只轻微跟手。 */
const INNER_COMMIT_PX = 72;
const INNER_MAX_PX = 96;
const ROW_ACTION_PX = 60;
const WHEEL_COMMIT_PX = 140;
/** 触控板惯性会持续发事件，停这么久才算下一次手势。 */
const WHEEL_QUIET_MS = 180;

interface Drag {
  move: (dx: number) => void;
  /** `speed` 为松手前的横向速度（px/ms），向右为正。 */
  end: (dx: number, speed: number) => void;
  cancel: () => void;
}

/** 手指或指针下有能横向滚动、自己处理拖动或正在输入的内容时，不抢手势。 */
function ownsHorizontal(target: EventTarget | null, root: HTMLElement): boolean {
  if (!(target instanceof Element)) return true;
  for (let el: Element | null = target; el && el !== root; el = el.parentElement) {
    const cs = window.getComputedStyle(el);
    if (cs.touchAction === "none") return true;
    if (/^(auto|scroll)$/.test(cs.overflowX) && el.scrollWidth > el.clientWidth + 1) return true;
  }
  return false;
}

/** 变量只写在舞台的各块上且不向下继承，长对话里跟手时不用重算整页样式。 */
function setPaneVar(stage: HTMLElement, name: string, value: string | null) {
  for (const el of stage.children) {
    if (el instanceof HTMLElement) el.style.setProperty(name, value);
  }
}

function pageDrag(stage: HTMLElement, app: HTMLElement, dir: 1 | -1): Drag | null {
  const s = useMesh.getState();
  const view = s.mode === "settings" ? "chat" : s.narrowView;
  if (view === "list") return null;
  const active = sessionById(s.sessions, s.activeId);
  if (dir < 0 && (view !== "chat" || s.mode !== "chat" || !active)) return null;
  const toSession =
    s.mode === "chat" &&
    view === "chat" &&
    s.returnStack.some((p) => sessionById(s.sessions, p.sessionId));
  const inner = dir > 0 && (hasInnerBack() || toSession);
  if (dir < 0 && active) openPanelBehind(active.id);
  const width = app.clientWidth || window.innerWidth;
  app.dataset.swipe = inner ? "inner" : dir > 0 ? "back" : "next";
  const clear = () => {
    delete app.dataset.swipe;
    setPaneVar(stage, "--swipe-x", null);
    setPaneVar(stage, "--swipe-p", null);
  };
  return {
    move: (dx) => {
      const along = Math.min(width, Math.max(0, dx * dir));
      const shown = inner ? INNER_MAX_PX * (1 - Math.exp(-along / (INNER_MAX_PX * 2))) : along;
      setPaneVar(stage, "--swipe-x", `${Math.round(shown * dir)}px`);
      setPaneVar(stage, "--swipe-p", (shown / width).toFixed(3));
    },
    end: (dx, speed) => {
      const along = dx * dir;
      const v = speed * dir;
      const far = along > (inner ? INNER_COMMIT_PX : width * COMMIT_RATIO);
      const flick = along > FLICK_MIN_PX && v > FLICK_PX_PER_MS;
      // 快松手时往回带就是反悔。
      if ((far && v > -FLICK_PX_PER_MS) || flick) {
        tapFeedback();
        flushSync(() => {
          if (dir > 0) dispatchBack();
          else if (active) togglePanel(active.id, true);
        });
      }
      clear();
    },
    cancel: clear,
  };
}

const openRowOf = (root: HTMLElement) => root.querySelector<HTMLElement>("[data-swiped]");

function closeRow(row: HTMLElement | null) {
  if (!row) return;
  delete row.dataset.swiped;
  delete row.dataset.swiping;
  row.style.removeProperty("--row-x");
}

function rowDrag(target: EventTarget | null, root: HTMLElement, dir: 1 | -1): Drag | null {
  const acts = target instanceof Element ? target.closest("[data-session-id]") : null;
  const row = acts instanceof HTMLElement ? acts : null;
  const opened = openRowOf(root);
  if (opened && opened !== row) closeRow(opened);
  const count = row?.querySelectorAll("[data-row-acts] button").length ?? 0;
  if (!row || count === 0 || (dir > 0 && row !== opened)) return null;
  const width = count * ROW_ACTION_PX;
  const base = row === opened ? -width : 0;
  const at = (dx: number) => Math.max(-width, Math.min(0, base + dx));
  row.dataset.swiping = "";
  return {
    move: (dx) => row.style.setProperty("--row-x", `${Math.round(at(dx))}px`),
    end: (dx, speed) => {
      const open =
        Math.abs(speed) > FLICK_PX_PER_MS ? speed < 0 : at(dx) < -width * (base ? 0.7 : 0.4);
      if (!open) return closeRow(row);
      row.style.setProperty("--row-x", `${-width}px`);
      if (!base) tapFeedback();
      row.dataset.swiped = "";
      delete row.dataset.swiping;
    },
    cancel: () => closeRow(row),
  };
}

/** 手机：在 `stageRef` 内横滑。 */
function bindTouch(stage: HTMLElement, app: HTMLElement) {
  let start: { id: number; x: number; y: number; t: number; target: EventTarget | null } | null =
    null;
  let drag: Drag | null = null;
  let samples: { x: number; t: number }[] = [];

  const finger = (e: TouchEvent) =>
    Array.from(e.changedTouches).find((t) => t.identifier === start?.id);
  const reset = () => {
    start = null;
    drag = null;
    samples = [];
  };
  const abort = () => {
    drag?.cancel();
    reset();
  };
  // 系统接管手势（如屏幕边缘返回）时，露出一半的行操作也收起。
  const onCancel = () => {
    abort();
    closeRow(openRowOf(stage));
  };

  const onStart = (e: TouchEvent) => {
    const t = e.touches[0];
    // 第二根手指落下是缩放，不是切页。
    if (e.touches.length !== 1 || !t) return abort();
    start = { id: t.identifier, x: t.clientX, y: t.clientY, t: e.timeStamp, target: e.target };
  };
  const onMove = (e: TouchEvent) => {
    const t = finger(e);
    if (!start || !t) return;
    const dx = t.clientX - start.x;
    const dy = t.clientY - start.y;
    if (!drag) {
      if (Math.hypot(dx, dy) < SLOP_PX) return;
      const dir = dx > 0 ? 1 : -1;
      const sideways = Math.abs(dx) > Math.abs(dy) * 1.5;
      const late = e.timeStamp - start.t > HOLD_MS;
      const selecting = window.getSelection()?.isCollapsed === false;
      if (!sideways) closeRow(openRowOf(stage));
      if (
        sideways &&
        !late &&
        !selecting &&
        e.cancelable &&
        !isEditableTarget(start.target) &&
        !stage.querySelector("[data-fullscreen-overlay]") &&
        !ownsHorizontal(start.target, stage)
      ) {
        drag = rowDrag(start.target, stage, dir) ?? pageDrag(stage, app, dir);
      }
      if (!drag) return reset();
    }
    e.preventDefault();
    samples = [...samples.filter((p) => e.timeStamp - p.t < 80), { x: t.clientX, t: e.timeStamp }];
    drag.move(dx);
  };
  const onEnd = (e: TouchEvent) => {
    const t = finger(e);
    if (!start || !t) return;
    const first = samples[0];
    const elapsed = first ? e.timeStamp - first.t : 0;
    // 停住再松手时，窗口内的样本早已过期。
    const last = samples[samples.length - 1];
    const fresh = last !== undefined && e.timeStamp - last.t < 80;
    drag?.end(
      t.clientX - start.x,
      first && fresh && elapsed > 0 ? (t.clientX - first.x) / elapsed : 0,
    );
    reset();
  };
  // 操作露出时，点别处只是收起。
  const onClick = (e: MouseEvent) => {
    const row = openRowOf(stage);
    if (!row) return;
    const inActs = e.target instanceof Element && e.target.closest("[data-row-acts]") !== null;
    if (!inActs || !row.contains(e.target as Node)) {
      e.preventDefault();
      e.stopPropagation();
    }
    closeRow(row);
  };

  stage.addEventListener("touchstart", onStart, { passive: true });
  stage.addEventListener("touchmove", onMove, { passive: false });
  stage.addEventListener("touchend", onEnd);
  stage.addEventListener("touchcancel", onCancel);
  stage.addEventListener("click", onClick, true);
  return () => {
    onCancel();
    stage.removeEventListener("touchstart", onStart);
    stage.removeEventListener("touchmove", onMove);
    stage.removeEventListener("touchend", onEnd);
    stage.removeEventListener("touchcancel", onCancel);
    stage.removeEventListener("click", onClick, true);
  };
}

/** 后退一处：设置页和窄窗口走返回键同一条路；在工作区里先退出正在看的文件或差异。 */
export function navigateBack(narrow: boolean, inPanel: boolean): boolean {
  if (narrow || useMesh.getState().mode === "settings") return dispatchBack();
  return (inPanel && dispatchViewBack()) || stepTrail(-1);
}

/** Mac：触控板双指横滑。边缘箭头随滑动浮现，够远就走一处。 */
function bindTrackpad(stage: HTMLElement, app: HTMLElement, narrow: boolean) {
  let total = 0;
  let spent = false;
  let timer = 0;
  const hide = () => {
    delete app.dataset.cue;
    setPaneVar(stage, "--cue-p", null);
  };
  const settle = () => {
    total = 0;
    spent = false;
    hide();
  };
  const onWheel = (e: WheelEvent) => {
    if (e.ctrlKey || e.metaKey || e.shiftKey || e.deltaMode !== 0) return;
    window.clearTimeout(timer);
    timer = window.setTimeout(settle, WHEEL_QUIET_MS);
    if (spent) return;
    const sideways = Math.abs(e.deltaX) > Math.abs(e.deltaY) * 2;
    if (total === 0) {
      if (!sideways) {
        // 竖着滚起来的整次手势都不算横滑。
        spent = e.deltaY !== 0;
        return;
      }
      if (hasBlockingOverlay() || ownsHorizontal(e.target, stage)) {
        spent = true;
        return;
      }
    }
    total -= e.deltaX;
    const progress = Math.min(1, Math.abs(total) / WHEEL_COMMIT_PX);
    app.dataset.cue = total > 0 ? "back" : "next";
    setPaneVar(stage, "--cue-p", progress.toFixed(2));
    if (progress < 1) return;
    spent = true;
    hide();
    const inPanel =
      e.target instanceof Element && e.target.closest("[data-workspace-panel]") !== null;
    if (total > 0) navigateBack(narrow, inPanel);
    else stepTrail(1);
  };
  stage.addEventListener("wheel", onWheel, { passive: true });
  return () => {
    window.clearTimeout(timer);
    settle();
    stage.removeEventListener("wheel", onWheel);
  };
}

export function useSwipeNav(
  stageRef: RefObject<HTMLElement | null>,
  appRef: RefObject<HTMLElement | null>,
  opts: { narrow: boolean; trackpad: boolean; disabled: boolean },
) {
  const { narrow, trackpad, disabled } = opts;
  useEffect(() => {
    const stage = stageRef.current;
    const app = appRef.current;
    if (!stage || !app || disabled) return;
    const offTouch = narrow ? bindTouch(stage, app) : undefined;
    const offPad = trackpad ? bindTrackpad(stage, app, narrow) : undefined;
    return () => {
      offTouch?.();
      offPad?.();
    };
  }, [stageRef, appRef, narrow, trackpad, disabled]);
}
