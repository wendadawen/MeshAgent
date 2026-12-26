// 网页实况隐藏输入法代理 Hook：统一接入中文 IME 组合守卫，避免 macOS 输入法确认上屏误发 Enter，同时支持快捷键与剪贴板同步。

import {
  type ChangeEvent,
  type ClipboardEvent,
  type CompositionEvent,
  type KeyboardEvent,
  type RefObject,
  useCallback,
  useRef,
} from "react";
import { useCompositionGuard } from "../../components/keys";
import type { WebCdpInputEvent } from "../../protocol";
import { reportError } from "../../state/errors";
import { copyAsyncText } from "../../state/ui";
import { extractCdpSelection } from "../../state/workspace";
import { keyModifierMask, SPECIAL_CDP_KEYS } from "./webViewport";

export function useStageIme(opts: {
  attachedTabRef: RefObject<string | null>;
  overlayOpen?: boolean;
  sendInput: (tabId: string, input: WebCdpInputEvent, report?: boolean) => Promise<void>;
}) {
  const { attachedTabRef, overlayOpen = false, sendInput } = opts;
  const imeInputRef = useRef<HTMLInputElement | null>(null);
  const imeComposingRef = useRef(false);
  const lastImePosRef = useRef<{ x: number; y: number } | null>(null);
  const imeGuard = useCompositionGuard();

  const focusImeAt = useCallback(
    (clientX: number, clientY: number) => {
      if (overlayOpen) return;
      const ime = imeInputRef.current;
      if (!ime) return;
      const maxX = Math.max(8, window.innerWidth - 24);
      const maxY = Math.max(8, window.innerHeight - 24);
      const nextX = Math.max(8, Math.min(maxX, Math.round(clientX)));
      const nextY = Math.max(8, Math.min(maxY, Math.round(clientY)));
      const prev = lastImePosRef.current;
      if (!prev || Math.hypot(nextX - prev.x, nextY - prev.y) > 8) {
        lastImePosRef.current = { x: nextX, y: nextY };
        ime.style.setProperty("--ime-x", `${nextX}px`);
        ime.style.setProperty("--ime-y", `${nextY}px`);
      }
      // 已聚焦时不再反复 focus，避免 macOS 每次点击画布触发输入法 ViewBridge 重连风暴。
      if (document.activeElement !== ime) {
        ime.focus({ preventScroll: true });
      }
    },
    [overlayOpen],
  );

  const resetIme = useCallback(() => {
    imeComposingRef.current = false;
    lastImePosRef.current = null;
    imeGuard.reset();
    const ime = imeInputRef.current;
    if (ime) {
      ime.value = "";
      if (document.activeElement === ime) ime.blur();
    }
  }, [imeGuard]);

  const onKeyDown = useCallback(
    (e: KeyboardEvent<HTMLInputElement>) => {
      const id = attachedTabRef.current;
      if (!id || overlayOpen) return;
      // 先调用 imeGuard 避免 imeComposingRef 短路吞掉 compositionend 窗口后的状态判定。
      if (imeGuard.shouldIgnoreKeyDown(e) || imeComposingRef.current) return;
      if (e.metaKey || e.ctrlKey) {
        const lower = e.key.toLowerCase();
        const modifiers = keyModifierMask(e);
        if (lower === "v" && !e.altKey && !e.shiftKey) {
          // 放行原生 paste 事件，由 onPaste 直接读取系统剪贴板并插入远程页面。
          return;
        }
        if ((lower === "c" || lower === "x") && !e.altKey && !e.shiftKey) {
          e.preventDefault();
          const extracted = extractCdpSelection(id)
            .then((text) => (attachedTabRef.current === id ? text : ""))
            .catch((err) => {
              if (attachedTabRef.current === id) reportError(err);
              return "";
            });
          void copyAsyncText(extracted, "已复制选中内容").then((copied) => {
            if (lower === "x" && copied === true && attachedTabRef.current === id) {
              void sendInput(id, { kind: "shortcut", key: "x", modifiers });
            }
          });
          return;
        }
        if (lower === "a" || lower === "z" || lower === "y") {
          e.preventDefault();
          void sendInput(id, { kind: "shortcut", key: lower, modifiers });
        }
        return;
      }
      if (SPECIAL_CDP_KEYS.has(e.key)) {
        e.preventDefault();
        void sendInput(id, { kind: "key", key: e.key });
      }
    },
    [attachedTabRef, overlayOpen, imeGuard, sendInput],
  );

  const onChange = useCallback(
    (e: ChangeEvent<HTMLInputElement>) => {
      if (imeComposingRef.current || overlayOpen) {
        if (overlayOpen) e.target.value = "";
        return;
      }
      const text = e.target.value;
      e.target.value = "";
      const id = attachedTabRef.current;
      if (!id || !text) return;
      // 单个可打印 ASCII 走真实键盘事件（让密码框/验证码/风控脚本收到完整 keydown+keyup），同时完全不干扰中文输入法起词。
      if (text.length === 1 && text >= " " && text <= "~") {
        void sendInput(id, { kind: "key", key: text });
        return;
      }
      void sendInput(id, { kind: "text", text });
    },
    [attachedTabRef, overlayOpen, sendInput],
  );

  const onCompositionStart = useCallback(() => {
    imeComposingRef.current = true;
    imeGuard.onCompositionStart();
  }, [imeGuard]);

  const onCompositionEnd = useCallback(
    (e: CompositionEvent<HTMLInputElement>) => {
      imeComposingRef.current = false;
      lastImePosRef.current = null;
      imeGuard.onCompositionEnd(e);
      const text = e.currentTarget.value;
      e.currentTarget.value = "";
      const id = attachedTabRef.current;
      if (id && !overlayOpen && text) void sendInput(id, { kind: "text", text });
    },
    [attachedTabRef, overlayOpen, imeGuard, sendInput],
  );

  // 组合输入期间失焦可能不派发 compositionend，必须在 blur 时复位标志位防止键盘永久瘫痪。
  const onBlur = useCallback(() => {
    imeComposingRef.current = false;
    imeGuard.reset();
    if (imeInputRef.current) imeInputRef.current.value = "";
  }, [imeGuard]);

  const onPaste = useCallback(
    (e: ClipboardEvent<HTMLInputElement>) => {
      const id = attachedTabRef.current;
      if (!id || overlayOpen || imeComposingRef.current) return;
      const text = e.clipboardData.getData("text");
      if (!text) return;
      e.preventDefault();
      void sendInput(id, { kind: "text", text });
    },
    [attachedTabRef, overlayOpen, sendInput],
  );

  return {
    imeInputRef,
    focusImeAt,
    resetIme,
    imeHandlers: { onKeyDown, onChange, onCompositionStart, onCompositionEnd, onBlur, onPaste },
  };
}
