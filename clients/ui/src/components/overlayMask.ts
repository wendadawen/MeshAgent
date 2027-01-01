// 浮层显隐引用计数与遮罩防误关钩子：精准通知桌面原生浏览器避让弹出浮层，并统一遮罩按下/抬起同目标点击语义。

import { useEffect, useRef, useSyncExternalStore, type MouseEvent, type PointerEvent } from "react";

let maskCount = 0;
const listeners = new Set<() => void>();

function emit() {
  for (const fn of [...listeners]) fn();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function getOverlayMaskCount(): number {
  return maskCount;
}

export function pushOverlayMask(): () => void {
  maskCount += 1;
  emit();
  let released = false;
  return () => {
    if (released) return;
    released = true;
    maskCount = Math.max(0, maskCount - 1);
    emit();
  };
}

/** 浮层组件在挂载/打开期间登记遮罩计数，卸载或关闭时自动释放。 */
export function useRegisterOverlayMask(active = true) {
  useEffect(() => {
    if (!active) return;
    return pushOverlayMask();
  }, [active]);
}

/** 订阅当前是否存在活跃的 UI 浮层（Popover / Dialog / Lightbox / 右键菜单 / 命令面板等）。 */
export function useOverlayMaskCount(): number {
  return useSyncExternalStore(subscribe, getOverlayMaskCount, getOverlayMaskCount);
}

/** 统一遮罩层点击关闭守卫：仅当 pointerdown 与 click 均落在遮罩自身时触发，避免内容区拖选抬手误关。 */
export function useBackdropDismiss(
  onDismiss: (() => void) | undefined,
  opts?: { enabled?: boolean; stopPropagation?: boolean },
) {
  const downRef = useRef(false);
  const enabled = opts?.enabled ?? true;
  const stop = opts?.stopPropagation ?? false;
  return {
    onPointerDown: (e: PointerEvent<HTMLElement>) => {
      downRef.current = enabled && e.target === e.currentTarget;
      if (stop && downRef.current) e.stopPropagation();
    },
    onPointerCancel: () => {
      downRef.current = false;
    },
    onClick: (e: MouseEvent<HTMLElement>) => {
      const fromBackdrop = downRef.current;
      downRef.current = false;
      if (enabled && fromBackdrop && e.target === e.currentTarget) {
        if (stop) e.stopPropagation();
        onDismiss?.();
      }
    },
  };
}
