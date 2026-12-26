// 键盘判断：中文输入法确认上屏的 Enter 不能当作提交。

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  type CompositionEvent,
  type KeyboardEvent,
} from "react";

/** WKWebView 中 compositionend 后紧随同帧伴随 Enter / Escape 的最大拦截窗口（毫秒）。 */
const POST_COMPOSITION_KEY_MS = 24;

/** WKWebView 中输入法上屏后补发的 Enter 带 keyCode 229，isComposing 已为 false。 */
export function isComposing(e: KeyboardEvent): boolean {
  return e.nativeEvent.isComposing || e.keyCode === 229 || e.key === "Process";
}

/** 原生 DOM `window`/`document` keydown 监听器的输入法组词态判断。 */
export function isNativeImeEvent(e: globalThis.KeyboardEvent): boolean {
  return e.isComposing || e.keyCode === 229 || e.key === "Process";
}

function isPostCompositionCommitKey(key: string): boolean {
  return key === "Enter" || key === "Escape";
}

/** 阻断组词中及 compositionend 后伴随的 Escape 冒泡与默认行为，防止穿透全局 Escape 栈误关浮层。 */
function suppressImeEscape(e: KeyboardEvent): void {
  if (e.key !== "Escape") return;
  if (typeof e.preventDefault === "function") e.preventDefault();
  if (typeof e.stopPropagation === "function") e.stopPropagation();
  if (typeof e.nativeEvent?.stopPropagation === "function") e.nativeEvent.stopPropagation();
}

/** 判断是否为 WebKit 在 compositionend 同帧伴随派发的上屏 Enter 或取消预编辑 Escape。 */
function isPostCompositionKey(e: KeyboardEvent, compositionEndAt: number | null): boolean {
  if (compositionEndAt === null || !isPostCompositionCommitKey(e.key)) return false;
  const delta = e.timeStamp - compositionEndAt;
  return delta >= 0 && delta <= POST_COMPOSITION_KEY_MS;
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

/** 复用输入法组词态防护：拦截组词中及 WKWebView compositionend 同帧伴随的 Enter / Escape。 */
export function useCompositionGuard() {
  const composingKeyAtRef = useRef<number | null>(null);
  const postCompEndAtRef = useRef<number | null>(null);
  const postCompRafRef = useRef<number | null>(null);

  const clear = useCallback(() => {
    postCompEndAtRef.current = null;
    if (postCompRafRef.current !== null) {
      window.cancelAnimationFrame(postCompRafRef.current);
      postCompRafRef.current = null;
    }
  }, []);

  const reset = useCallback(() => {
    composingKeyAtRef.current = null;
    clear();
  }, [clear]);

  useEffect(() => clear, [clear]);

  const onCompositionStart = useCallback(() => {
    composingKeyAtRef.current = null;
    clear();
  }, [clear]);

  const onCompositionEnd = useCallback(
    (e: CompositionEvent) => {
      const keyAt = composingKeyAtRef.current;
      composingKeyAtRef.current = null;
      // 仅当组合期尚未显式处理过 Enter/Escape 时开启短窗口（WKWebView 的 Process/229 不置位 composingKeyAtRef，
      // 因此其后的 compositionend 仍会拦截 1ms 尾随 Enter/Escape）。
      const keyHandledBeforeEnd =
        keyAt !== null && e.timeStamp - keyAt >= 0 && e.timeStamp - keyAt <= 80;
      if (!keyHandledBeforeEnd) {
        clear();
        postCompEndAtRef.current = e.timeStamp;
        postCompRafRef.current = window.requestAnimationFrame(() => {
          postCompEndAtRef.current = null;
          postCompRafRef.current = null;
        });
      }
    },
    [clear],
  );

  const shouldIgnoreKeyDown = useCallback(
    (e: KeyboardEvent) => {
      if (isComposing(e)) {
        clear();
        if (isPostCompositionCommitKey(e.key)) {
          composingKeyAtRef.current = e.timeStamp;
          suppressImeEscape(e);
        }
        return true;
      }
      const postCompAt = postCompEndAtRef.current;
      clear();
      if (isPostCompositionKey(e, postCompAt)) {
        suppressImeEscape(e);
        return true;
      }
      return false;
    },
    [clear],
  );

  return useMemo(
    () => ({ onCompositionStart, onCompositionEnd, shouldIgnoreKeyDown, reset }),
    [onCompositionStart, onCompositionEnd, shouldIgnoreKeyDown, reset],
  );
}
