// 输入舱非受控本地草稿与零回流自适应高度 Hook：
// 连续输入直接走原生 textarea（0 次 React 重渲染、同行零 --ta-h 写回流），仅在空↔非空边界更新发送按钮态，
// 并在 200ms 停顿、IME 结束、失焦、发送前与切会话时同步到全局 store，根治打字“慢半拍”。

import { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { useMesh } from "../../state/store";
import type { Draft } from "../../state/types";
import { syncDraftText } from "../../state/ui";

const DRAFT_SYNC_DEBOUNCE_MS = 200;

export function useComposerDraft(opts: {
  sid: string;
  hubId: string | null;
  storeDraft: Draft | undefined;
  inputRef: RefObject<HTMLTextAreaElement | null>;
}) {
  const { sid, hubId, storeDraft, inputRef } = opts;
  const initialText = storeDraft?.text ?? "";
  const [hasText, setHasText] = useState(() => initialText.trim().length > 0);
  const textRef = useRef(initialText);
  const dirtyRef = useRef(false);
  const prevScopeRef = useRef({ sid, hubId });
  const lastSyncedStoreRef = useRef<Draft | undefined>(storeDraft);
  const draftTimerRef = useRef<number | null>(null);
  const resizeRafRef = useRef<number | null>(null);
  const lastTaHRef = useRef(0);
  const resizeShrinkRef = useRef(false);

  const clearDraftTimer = useCallback(() => {
    if (draftTimerRef.current !== null) {
      window.clearTimeout(draftTimerRef.current);
      draftTimerRef.current = null;
    }
  }, []);

  const scheduleResize = useCallback(
    (mayShrink: boolean) => {
      if (mayShrink) resizeShrinkRef.current = true;
      if (resizeRafRef.current !== null) return;
      resizeRafRef.current = window.requestAnimationFrame(() => {
        resizeRafRef.current = null;
        const needShrink = resizeShrinkRef.current;
        resizeShrinkRef.current = false;
        const el = inputRef.current;
        if (!el) return;
        if (!el.value) {
          if (lastTaHRef.current !== 0) {
            lastTaHRef.current = 0;
            el.style.removeProperty("--ta-h");
          }
          return;
        }
        // 正向输入且未溢出当前高度时零样式写入，避免每敲一字先缩成 0px 再双倍强制回流。
        if (!needShrink) {
          const sh = el.scrollHeight;
          if (sh <= el.clientHeight + 1) return;
          if (sh > 0 && sh !== lastTaHRef.current) {
            lastTaHRef.current = sh;
            el.style.setProperty("--ta-h", `${sh}px`);
          }
          return;
        }
        if (lastTaHRef.current === 0) return;
        el.style.setProperty("--ta-h", "0px");
        const nextH = Math.max(0, el.scrollHeight);
        if (nextH > 0) {
          lastTaHRef.current = nextH;
          el.style.setProperty("--ta-h", `${nextH}px`);
        } else {
          lastTaHRef.current = 0;
          el.style.removeProperty("--ta-h");
        }
      });
    },
    [inputRef],
  );

  const applyDomText = useCallback(
    (next: string) => {
      const shrank = next.length < textRef.current.length;
      textRef.current = next;
      const el = inputRef.current;
      if (el && el.value !== next) el.value = next;
      const nextHasText = next.trim().length > 0;
      setHasText((prev) => (prev === nextHasText ? prev : nextHasText));
      scheduleResize(shrank || next.length === 0);
    },
    [inputRef, scheduleResize],
  );

  const flushText = useCallback(
    (targetSid = sid, nextText = textRef.current, expectedHub = hubId) => {
      clearDraftTimer();
      dirtyRef.current = false;
      if (useMesh.getState().hubId !== expectedHub) return;
      syncDraftText(targetSid, nextText);
      lastSyncedStoreRef.current = useMesh.getState().drafts[targetSid];
    },
    [sid, hubId, clearDraftTimer],
  );

  const commitLocalText = useCallback(
    (nextText: string, forceFlush = false) => {
      const prevText = textRef.current;
      const prevEmpty = prevText.length === 0;
      const nextEmpty = nextText.length === 0;
      const shrank = nextText.length < prevText.length;
      textRef.current = nextText;
      const nextHasText = nextText.trim().length > 0;
      setHasText((prev) => (prev === nextHasText ? prev : nextHasText));
      scheduleResize(shrank);
      if (forceFlush || prevEmpty !== nextEmpty) {
        flushText(sid, nextText, hubId);
        return;
      }
      dirtyRef.current = true;
      clearDraftTimer();
      draftTimerRef.current = window.setTimeout(() => {
        draftTimerRef.current = null;
        flushText(sid, textRef.current, hubId);
      }, DRAFT_SYNC_DEBOUNCE_MS);
    },
    [sid, hubId, scheduleResize, flushText, clearDraftTimer],
  );

  // 首次挂载确保原生 textarea 载入初始草稿文本。
  useLayoutEffect(() => {
    const el = inputRef.current;
    if (el && el.value !== textRef.current) el.value = textRef.current;
    scheduleResize(false);
  }, [inputRef, scheduleResize]);

  // 切会话/Hub 时先将同 Hub 的待写文本刷回旧会话，再把新会话草稿写入原生 textarea。
  useLayoutEffect(() => {
    const prev = prevScopeRef.current;
    if (prev.sid === sid && prev.hubId === hubId) return;
    if (dirtyRef.current && prev.hubId === hubId) {
      clearDraftTimer();
      dirtyRef.current = false;
      if (useMesh.getState().hubId === prev.hubId) {
        syncDraftText(prev.sid, textRef.current);
      }
    } else {
      clearDraftTimer();
      dirtyRef.current = false;
    }
    prevScopeRef.current = { sid, hubId };
    const fresh = useMesh.getState().drafts[sid];
    lastSyncedStoreRef.current = fresh;
    applyDomText(fresh?.text ?? "");
  }, [sid, hubId, clearDraftTimer, applyDomText]);

  // 监听外部写入（fillComposer、撤回排队回填、发送失败回填或发送后清空），在绘制前同步 DOM 零闪烁。
  useLayoutEffect(() => {
    if (prevScopeRef.current.sid !== sid || prevScopeRef.current.hubId !== hubId) return;
    if (storeDraft === lastSyncedStoreRef.current) return;
    clearDraftTimer();
    dirtyRef.current = false;
    lastSyncedStoreRef.current = storeDraft;
    const next = storeDraft?.text ?? "";
    if (textRef.current !== next || (inputRef.current && inputRef.current.value !== next)) {
      applyDomText(next);
    }
  }, [storeDraft, sid, hubId, clearDraftTimer, applyDomText, inputRef]);

  useEffect(
    () => () => {
      if (dirtyRef.current) {
        clearDraftTimer();
        dirtyRef.current = false;
        const scope = prevScopeRef.current;
        if (useMesh.getState().hubId === scope.hubId) {
          syncDraftText(scope.sid, textRef.current);
        }
      } else {
        clearDraftTimer();
      }
      if (resizeRafRef.current !== null) window.cancelAnimationFrame(resizeRafRef.current);
    },
    [clearDraftTimer],
  );

  return { hasText, textRef, flushText, commitLocalText };
}
