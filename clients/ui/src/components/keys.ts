// 键盘判断：中文输入法确认上屏的 Enter 不能当作提交。

import type { KeyboardEvent } from "react";

/** WKWebView 中 compositionend 后紧随同帧伴随 Enter 的最大拦截窗口（毫秒）。 */
export const POST_COMPOSITION_ENTER_MS = 24;

/** WKWebView 中输入法上屏后补发的 Enter 带 keyCode 229，isComposing 已为 false。 */
export function isComposing(e: KeyboardEvent): boolean {
  return e.nativeEvent.isComposing || e.keyCode === 229 || e.key === "Process";
}

/** 原生 DOM `window`/`document` keydown 监听器的输入法组词态判断。 */
export function isNativeImeEvent(e: globalThis.KeyboardEvent): boolean {
  return e.isComposing || e.keyCode === 229 || e.key === "Process";
}

/** 判断是否为 WebKit 在 compositionend 同帧伴随派发的上屏 Enter。 */
export function isPostCompositionEnter(e: KeyboardEvent, compositionEndAt: number | null): boolean {
  if (compositionEndAt === null || e.key !== "Enter") return false;
  const delta = e.timeStamp - compositionEndAt;
  return delta >= 0 && delta <= POST_COMPOSITION_ENTER_MS;
}

/** 不在输入法组词中的 Enter。 */
export function isPlainEnter(e: KeyboardEvent): boolean {
  return e.key === "Enter" && !isComposing(e);
}
