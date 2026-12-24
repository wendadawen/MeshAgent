// 输入舱非受控本地草稿与零回流自适应高度 Hook：
// 连续输入直接走原生 textarea（0 次 React 重渲染、同行零 --ta-h 写回流），仅在空↔非空边界更新发送按钮态，
// 并在 200ms 停顿、IME 结束、失焦、发送前与切会话时同步到全局 store，根治打字“慢半拍”。

import { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { loadPersistedHubDraft } from "../../state/drafts";
import { useMesh } from "../../state/store";
import type { Draft } from "../../state/types";
import { syncDraftText, syncDraftTextForHub } from "../../state/ui";
import { clamp, useDragSize } from "../hooks";

const DRAFT_SYNC_DEBOUNCE_MS = 200;

/** 输入舱顶部抓手拖动调高 Hook：拖动期直写局部 CSS 变量，松手一次落盘偏好。 */
export function useComposerHeightDrag(
  inputRef: RefObject<HTMLTextAreaElement | null>,
  boxRef: RefObject<HTMLDivElement | null>,
  onCommitInputMin: (next: number) => void,
) {
  const dragRafRef = useRef<number | null>(null);
  const dragPendingRef = useRef(0);

  useEffect(
    () => () => {
      if (dragRafRef.current !== null) window.cancelAnimationFrame(dragRafRef.current);
    },
    [],
  );

  return useDragSize({
    axis: "y",
    sign: -1,
    get: () => inputRef.current?.offsetHeight ?? 0,
    apply: (h) => {
      dragPendingRef.current = clamp(Math.round(h), 0, Math.round(window.innerHeight * 0.6));
      if (dragRafRef.current !== null) return;
      dragRafRef.current = window.requestAnimationFrame(() => {
        dragRafRef.current = null;
        boxRef.current?.style.setProperty("--input-min", `${dragPendingRef.current}px`);
      });
    },
    commit: (h) => {
      if (dragRafRef.current !== null) {
        window.cancelAnimationFrame(dragRafRef.current);
        dragRafRef.current = null;
      }
      boxRef.current?.style.removeProperty("--input-min");
      onCommitInputMin(clamp(Math.round(h), 0, Math.round(window.innerHeight * 0.6)));
    },
  });
}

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
  const lastWidthRef = useRef(0);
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
    (next: string, forceShrink = false) => {
      const shrank = forceShrink || next.length < textRef.current.length;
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
      if (useMesh.getState().hubId !== expectedHub) {
        syncDraftTextForHub(expectedHub, targetSid, nextText);
        return;
      }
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

  // 首次挂载确保原生 textarea 载入初始草稿文本；若内存为空则尝试从按 Hub 分桶缓存恢复。
  useLayoutEffect(() => {
    const scope = prevScopeRef.current;
    if (!textRef.current && scope.hubId && useMesh.getState().hubId === scope.hubId) {
      const restored = loadPersistedHubDraft(scope.hubId, scope.sid);
      if (restored) {
        syncDraftText(scope.sid, restored);
        lastSyncedStoreRef.current = useMesh.getState().drafts[scope.sid];
        applyDomText(restored, false);
        return;
      }
    }
    const el = inputRef.current;
    if (el && el.value !== textRef.current) el.value = textRef.current;
    scheduleResize(false);
  }, [inputRef, scheduleResize, applyDomText]);

  // 切会话/Hub 时先将待写文本刷回旧归属 Hub 与会话（已移除 Hub 自动忽略），再把新会话草稿写入原生 textarea。
  useLayoutEffect(() => {
    const prev = prevScopeRef.current;
    if (prev.sid === sid && prev.hubId === hubId) return;
    clearDraftTimer();
    if (dirtyRef.current) {
      dirtyRef.current = false;
      syncDraftTextForHub(prev.hubId, prev.sid, textRef.current);
    }
    prevScopeRef.current = { sid, hubId };
    let fresh = useMesh.getState().drafts[sid];
    if (!fresh?.text && hubId && useMesh.getState().hubId === hubId) {
      const restored = loadPersistedHubDraft(hubId, sid);
      if (restored) {
        syncDraftText(sid, restored);
        fresh = useMesh.getState().drafts[sid];
      }
    }
    lastSyncedStoreRef.current = fresh;
    // 切会话时强制允许收缩高度，避免短多行草稿切到长单行草稿后残留多余空白。
    applyDomText(fresh?.text ?? "", true);
  }, [sid, hubId, clearDraftTimer, applyDomText]);

  // 监听外部写入（fillComposer、撤回排队回填、发送失败回填或发送后清空），在绘制前同步 DOM 零闪烁。
  useLayoutEffect(() => {
    if (prevScopeRef.current.sid !== sid || prevScopeRef.current.hubId !== hubId) return;
    if (storeDraft === lastSyncedStoreRef.current) return;
    const prevSynced = lastSyncedStoreRef.current?.text ?? "";
    const storeText = storeDraft?.text ?? "";
    const localText = textRef.current;
    // 仅图片列表变更（草稿文本未变化）时绝不覆盖 DOM 中尚未落盘的防抖输入。
    if (storeText === prevSynced) {
      lastSyncedStoreRef.current = storeDraft;
      return;
    }
    // 异步发送失败触发 prependHubDraft 时，若本地仍有 200ms 内未落库的输入，保留前置回填并拼接本地尾巴。
    if (dirtyRef.current && prevSynced.trim().length > 0 && storeText.endsWith(`\n${prevSynced}`)) {
      const prefix = storeText.slice(0, storeText.length - prevSynced.length);
      const merged = prefix + localText;
      applyDomText(merged, true);
      flushText(sid, merged, hubId);
      return;
    }
    clearDraftTimer();
    dirtyRef.current = false;
    lastSyncedStoreRef.current = storeDraft;
    if (localText !== storeText || (inputRef.current && inputRef.current.value !== storeText)) {
      applyDomText(storeText, true);
    }
  }, [storeDraft, sid, hubId, clearDraftTimer, applyDomText, flushText, inputRef]);

  // 容器宽度变化（缩放窗口、收起侧栏、开关工作区）时重算自适应高度，避免换行裁切或底部留白。
  useEffect(() => {
    const el = inputRef.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    lastWidthRef.current = el.clientWidth;
    const ro = new ResizeObserver(() => {
      const w = el.clientWidth;
      if (w <= 0 || Math.abs(w - lastWidthRef.current) < 1) return;
      lastWidthRef.current = w;
      if (el.value.length > 0) scheduleResize(true);
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [inputRef, scheduleResize]);

  useEffect(
    () => () => {
      clearDraftTimer();
      if (dirtyRef.current) {
        dirtyRef.current = false;
        const scope = prevScopeRef.current;
        syncDraftTextForHub(scope.hubId, scope.sid, textRef.current);
      }
      if (resizeRafRef.current !== null) window.cancelAnimationFrame(resizeRafRef.current);
    },
    [clearDraftTimer],
  );

  return { hasText, textRef, flushText, commitLocalText };
}
