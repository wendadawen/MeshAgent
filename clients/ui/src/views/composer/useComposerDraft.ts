// 输入舱本地草稿与 rAF 自适应高度 Hook：连打期间仅更新本地状态并 200ms 防抖落盘，
// 在空↔非空边界、IME 结束、失焦、发送前与切会话时立即同步到全局 store，避免全站 selector 扇出。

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
  const [text, setText] = useState(() => storeDraft?.text ?? "");
  const textRef = useRef(text);
  const dirtyRef = useRef(false);
  const prevScopeRef = useRef({ sid, hubId });
  const lastSyncedStoreRef = useRef<Draft | undefined>(storeDraft);
  const draftTimerRef = useRef<number | null>(null);
  const resizeRafRef = useRef<number | null>(null);
  const lastTaHRef = useRef(0);

  const clearDraftTimer = useCallback(() => {
    if (draftTimerRef.current !== null) {
      window.clearTimeout(draftTimerRef.current);
      draftTimerRef.current = null;
    }
  }, []);

  const scheduleResize = useCallback(() => {
    if (resizeRafRef.current !== null) return;
    resizeRafRef.current = window.requestAnimationFrame(() => {
      resizeRafRef.current = null;
      const el = inputRef.current;
      if (!el) return;
      if (!el.value) {
        if (lastTaHRef.current !== 0) {
          lastTaHRef.current = 0;
          el.style.removeProperty("--ta-h");
        }
        return;
      }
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
  }, [inputRef]);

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
      const prevEmpty = textRef.current.length === 0;
      const nextEmpty = nextText.length === 0;
      textRef.current = nextText;
      setText(nextText);
      scheduleResize();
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

  // 切会话/Hub 时先将同 Hub 的待写文本刷回旧会话，再加载新会话草稿（在 layout 阶段执行，严禁 render 期 setState）。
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
    const freshText = fresh?.text ?? "";
    textRef.current = freshText;
    setText(freshText);
    scheduleResize();
  }, [sid, hubId, clearDraftTimer, scheduleResize]);

  // 监听外部写入（fillComposer、撤回排队回填、发送失败回填或清空）。
  useEffect(() => {
    if (prevScopeRef.current.sid !== sid || prevScopeRef.current.hubId !== hubId) return;
    if (storeDraft === lastSyncedStoreRef.current) return;
    clearDraftTimer();
    dirtyRef.current = false;
    lastSyncedStoreRef.current = storeDraft;
    const next = storeDraft?.text ?? "";
    if (textRef.current !== next) {
      textRef.current = next;
      setText(next);
      scheduleResize();
    }
  }, [storeDraft, sid, hubId, clearDraftTimer, scheduleResize]);

  useEffect(() => {
    scheduleResize();
  }, [sid, scheduleResize]);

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

  return { text, textRef, flushText, commitLocalText };
}
