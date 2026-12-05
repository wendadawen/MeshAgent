// 统一拦截中文/日文/韩文输入法（IME）组词与确认上屏期间的按键，
// 兼容 Chrome/Firefox 以及 macOS Safari / Tauri WKWebView 先触发 compositionend 再派发 keydown 的竞态。

import { useRef, type KeyboardEvent } from "react";

// macOS WKWebView / Safari 及部分第三方输入法在 compositionend 后同周期补发 keydown(Enter) 的保护窗口（毫秒）。
const COMPOSITION_END_GRACE_MS = 120;

function isImeConfirmReleaseKey(key: string): boolean {
  return key === "Enter" || key === " " || key === "Spacebar" || (key.length === 1 && key >= "0" && key <= "9");
}

export function useImeGuard() {
  const composingRef = useRef(false);
  const endedAtRef = useRef(0);

  const onCompositionStart = () => {
    composingRef.current = true;
    endedAtRef.current = 0;
  };

  const onCompositionEnd = () => {
    composingRef.current = false;
    endedAtRef.current = performance.now();
  };

  const onKeyUp = (event: KeyboardEvent) => {
    if (!composingRef.current && isImeConfirmReleaseKey(event.key)) {
      endedAtRef.current = 0;
    }
  };

  /**
   * 判断当前 keydown 是否属于 IME 组词或刚刚结束组词的尾随确认按键。
   * 返回 true 时调用方应忽略发送/确认/快捷键动作。
   */
  const isImeKeyDown = (event: KeyboardEvent): boolean => {
    const native = event.nativeEvent;
    if (composingRef.current || native.isComposing || event.key === "Process") {
      return true;
    }

    // Safari / Tauri WKWebView 在 compositionend 之后仍以 keyCode === 229 派发本次确认按键。
    if (native.keyCode === 229) {
      if (event.key === "Enter") {
        endedAtRef.current = 0;
      }
      return true;
    }

    // 部分第三方输入法在 compositionend 之后会以普通 keyCode === 13 补发 Enter；
    // 命中保护窗口时消费窗口并阻止默认换行，避免把上屏确认误判为发送或多余换行。
    if (
      event.key === "Enter" &&
      endedAtRef.current > 0 &&
      performance.now() - endedAtRef.current < COMPOSITION_END_GRACE_MS
    ) {
      endedAtRef.current = 0;
      event.preventDefault();
      return true;
    }

    if (endedAtRef.current > 0 && event.key !== "Enter") {
      endedAtRef.current = 0;
    }
    return false;
  };

  return {
    imeProps: { onCompositionStart, onCompositionEnd, onKeyUp },
    isImeKeyDown,
  };
}
