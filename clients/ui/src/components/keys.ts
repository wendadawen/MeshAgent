// 键盘判断：中文输入法确认上屏的 Enter 不能当作提交。

import type { KeyboardEvent } from "react";

export function isComposing(e: KeyboardEvent): boolean {
  return e.nativeEvent.isComposing || e.keyCode === 229;
}

/** 原生 DOM `window`/`document` keydown 监听器的输入法组词态判断。 */
export function isNativeImeEvent(e: globalThis.KeyboardEvent): boolean {
  return e.isComposing || e.keyCode === 229;
}

/** 组词中的按键交给输入法：Esc 只取消候选，不再冒泡去关浮层。 */
export function shouldIgnoreImeKeyDown(e: KeyboardEvent): boolean {
  if (!isComposing(e)) return false;
  if (e.key === "Escape") {
    e.preventDefault();
    e.stopPropagation();
  }
  return true;
}

/** 不在输入法组词中的 Enter。 */
export function isPlainEnter(e: KeyboardEvent): boolean {
  return e.key === "Enter" && !isComposing(e);
}

/** 判断事件目标是否为可编辑控件（input/textarea/select/contentEditable）。 */
export function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || target.isContentEditable;
}

/** 解析 1–9 数字快捷键；macOS 下 Option+1..9 产出符号字符，优先从 e.code 的 Digit1–9 还原。 */
export function parseDigitHotkey(e: globalThis.KeyboardEvent): number | null {
  if (/^[1-9]$/.test(e.key)) return Number(e.key);
  if (e.altKey || e.ctrlKey) {
    const match = /^Digit([1-9])$/.exec(e.code);
    if (match) return Number(match[1]);
  }
  return null;
}

/** 检查页面是否存在可见且未禁用的顶层浮层（弹层/下拉/模态框），避免全局快捷键穿透误触发底层操作。 */
export function hasBlockingOverlay(root?: HTMLElement | null): boolean {
  if (typeof document === "undefined") return false;
  const overlays = document.querySelectorAll('[data-mesh-popover], [data-ss-pop], [role="dialog"]');
  for (const el of overlays) {
    if (root && el.contains(root)) continue;
    if (el.closest("[hidden], [inert]")) continue;
    if (el instanceof HTMLElement) {
      const cs = window.getComputedStyle(el);
      if (cs.display === "none" || cs.visibility === "hidden" || cs.visibility === "collapse") {
        continue;
      }
    }
    return true;
  }
  return false;
}
