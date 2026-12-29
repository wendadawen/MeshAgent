// 输入舱非受控本地草稿与零回流自适应高度 Hook：
// 连续输入直接走原生 textarea（0 次 React 重渲染、同行零 --ta-h 写回流），仅在空↔非空边界更新发送按钮态，
// 并在 200ms 停顿、IME 结束、失焦、发送前与切会话时同步到全局 store，根治打字“慢半拍”。

import { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { flushPersistedDrafts, loadPersistedHubDraft } from "../../state/draftPersistence";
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
      if (dragRafRef.current !== null) {
        window.cancelAnimationFrame(dragRafRef.current);
        dragRafRef.current = null;
      }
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

const DRAFTS_STORAGE_KEY = "meshagent:drafts:v1";

function readDraftTextFromRaw(raw: string | null, hubId: string, sid: string): string {
  if (!raw) return "";
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return "";
    const bucket = (parsed as Record<string, unknown>)[hubId];
    if (!bucket || typeof bucket !== "object" || Array.isArray(bucket)) return "";
    const entry = (bucket as Record<string, unknown>)[sid];
    if (!entry || typeof entry !== "object" || Array.isArray(entry)) return "";
    const text = (entry as Record<string, unknown>).text;
    return typeof text === "string" ? text : "";
  } catch {
    return "";
  }
}

export function useComposerDraft(opts: {
  sid: string;
  hubId: string | null;
  storeDraft: Draft | undefined;
  inputRef: RefObject<HTMLTextAreaElement | null>;
  isNewChat?: boolean;
  onExternalTextChange?: () => void;
}) {
  const { sid, hubId, storeDraft, inputRef, isNewChat = false, onExternalTextChange } = opts;
  const isNewChatRef = useRef(isNewChat);
  isNewChatRef.current = isNewChat;
  const onExternalTextChangeRef = useRef(onExternalTextChange);
  onExternalTextChangeRef.current = onExternalTextChange;
  const initialText = storeDraft?.text ?? "";
  const [hasText, setHasText] = useState(() => initialText.trim().length > 0);
  const textRef = useRef(initialText);
  const dirtyRef = useRef(false);
  const initializedRef = useRef(false);
  const prevScopeRef = useRef({ sid, hubId });
  const lastSyncedStoreRef = useRef<Draft | undefined>(storeDraft);
  const draftTimerRef = useRef<number | null>(null);
  const resizeRafRef = useRef<number | null>(null);
  const cancelledResizeRef = useRef(false);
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
        // 正向输入或尚未写入 --ta-h（如空框切多行草稿）时跳过 0px 收缩探测，仍测量增长防卡死单行。
        if (!needShrink || lastTaHRef.current === 0) {
          const sh = el.scrollHeight;
          if (sh <= el.clientHeight + 1) return;
          if (sh > 0 && sh !== lastTaHRef.current) {
            lastTaHRef.current = sh;
            el.style.setProperty("--ta-h", `${sh}px`);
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

  // 合并首次挂载、切会话/Hub 恢复与外部草稿同步为单一 useLayoutEffect，消除恢复草稿首帧被旧 prop 清零闪烁。
  useLayoutEffect(() => {
    if (!initializedRef.current) {
      initializedRef.current = true;
      prevScopeRef.current = { sid, hubId };
      if (!textRef.current && hubId && useMesh.getState().hubId === hubId) {
        const restored = loadPersistedHubDraft(hubId, sid);
        if (restored) {
          syncDraftText(sid, restored);
          lastSyncedStoreRef.current = useMesh.getState().drafts[sid];
          applyDomText(restored, false);
          return;
        }
      }
      const el = inputRef.current;
      if (el && el.value !== textRef.current) el.value = textRef.current;
      scheduleResize(false);
      return;
    }

    const prev = prevScopeRef.current;
    if (prev.sid !== sid || prev.hubId !== hubId) {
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
      return;
    }

    const liveDraft =
      useMesh.getState().hubId === hubId ? useMesh.getState().drafts[sid] : storeDraft;
    const effectiveDraft = storeDraft === lastSyncedStoreRef.current ? storeDraft : liveDraft;
    if (effectiveDraft === lastSyncedStoreRef.current) return;
    const prevDraft = lastSyncedStoreRef.current;
    const prevSynced = prevDraft?.text ?? "";
    const storeText = effectiveDraft?.text ?? "";
    const localText = textRef.current;
    // 仅在非脏态或确实仅图片列表变更时跳过同步；防抖窗口内外部 fillComposer 同文本重置必须回写覆盖。
    const onlyImagesChanged =
      storeText === prevSynced &&
      effectiveDraft !== undefined &&
      (prevDraft === undefined
        ? effectiveDraft.images.length > 0
        : effectiveDraft.images !== prevDraft.images);
    if (storeText === prevSynced && (!dirtyRef.current || onlyImagesChanged)) {
      lastSyncedStoreRef.current = effectiveDraft;
      return;
    }
    // 异步发送失败触发 prependHubDraft 时，若本地仍有 200ms 内未落库的输入，保留前置回填并拼接本地尾巴。
    if (dirtyRef.current && prevSynced.length > 0 && storeText.endsWith(`\n${prevSynced}`)) {
      const prefix = storeText.slice(0, storeText.length - prevSynced.length);
      const merged = prefix + localText;
      applyDomText(merged, true);
      flushText(sid, merged, hubId);
      return;
    }
    clearDraftTimer();
    dirtyRef.current = false;
    lastSyncedStoreRef.current = effectiveDraft;
    if (localText !== storeText || (inputRef.current && inputRef.current.value !== storeText)) {
      applyDomText(storeText, true);
      onExternalTextChangeRef.current?.();
    }
  }, [storeDraft, sid, hubId, clearDraftTimer, applyDomText, flushText, inputRef, scheduleResize]);

  // 多标签页修改或清空持久化草稿时同步当前已挂载的输入框，过滤非当前 sid 变更并保护防抖内本地输入。
  useEffect(() => {
    if (!hubId || typeof window === "undefined") return;
    const onStorage = (e: StorageEvent) => {
      if (e.key !== null && e.key !== DRAFTS_STORAGE_KEY) return;
      if (useMesh.getState().hubId !== hubId) return;
      if (dirtyRef.current) return;
      if (e.key === DRAFTS_STORAGE_KEY && (e.oldValue !== null || e.newValue !== null)) {
        const oldText = readDraftTextFromRaw(e.oldValue, hubId, sid);
        const newText = readDraftTextFromRaw(e.newValue, hubId, sid);
        if (oldText === newText) return;
      }
      const remoteText = loadPersistedHubDraft(hubId, sid);
      if (
        remoteText === textRef.current &&
        remoteText === (lastSyncedStoreRef.current?.text ?? "")
      ) {
        return;
      }
      clearDraftTimer();
      dirtyRef.current = false;
      syncDraftText(sid, remoteText);
      lastSyncedStoreRef.current = useMesh.getState().drafts[sid];
      applyDomText(remoteText, true);
      onExternalTextChangeRef.current?.();
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, [hubId, sid, clearDraftTimer, applyDomText]);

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

  // 切后台或页面挂起前立即把防抖中的草稿落盘到 store 与 localStorage，回到前台时若 WebView 丢了未受控 DOM 值则自动回填。
  useEffect(() => {
    if (typeof window === "undefined") return;
    const flushNow = () => {
      const domVal = inputRef.current?.value;
      if (domVal && domVal !== textRef.current) {
        textRef.current = domVal;
        dirtyRef.current = true;
      }
      if (dirtyRef.current) {
        flushText(sid, textRef.current, hubId);
      }
      flushPersistedDrafts();
    };
    const onVisibility = () => {
      if (document.hidden) {
        flushNow();
        return;
      }
      const el = inputRef.current;
      if (el && !el.value && textRef.current) {
        el.value = textRef.current;
        scheduleResize(false);
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("pagehide", flushNow);
    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("pagehide", flushNow);
    };
  }, [sid, hubId, inputRef, flushText, scheduleResize]);

  // 仅在真正卸载时冲洗未落盘脏草稿；NewChat 仅在已提交/销毁（既非活跃也未暂存且无实时草稿）时跳过，
  // 切会话、切 Hub、快捷键、点击通知等离页动作仍同步落盘最后 200ms 防抖输入。
  useEffect(
    () => () => {
      if (draftTimerRef.current !== null) {
        window.clearTimeout(draftTimerRef.current);
        draftTimerRef.current = null;
      }
      if (dirtyRef.current) {
        dirtyRef.current = false;
        const scope = prevScopeRef.current;
        if (isNewChatRef.current) {
          const state = useMesh.getState();
          const stillActive = state.newChat?.key === scope.sid;
          const stashedInHub =
            scope.hubId !== null &&
            Object.prototype.hasOwnProperty.call(state.hubDrafts, scope.hubId) &&
            state.hubDrafts[scope.hubId]?.newChat?.key === scope.sid;
          const hasLiveDraft =
            state.hubId === scope.hubId &&
            Object.prototype.hasOwnProperty.call(state.drafts, scope.sid);
          if (!stillActive && !stashedInHub && !hasLiveDraft) {
            return;
          }
        }
        syncDraftTextForHub(scope.hubId, scope.sid, textRef.current);
      }
    },
    [],
  );

  // 独立管理 resize rAF 生命周期，避免依赖变化提前冲洗防抖草稿。
  useEffect(() => {
    if (cancelledResizeRef.current) {
      cancelledResizeRef.current = false;
      scheduleResize(false);
    }
    return () => {
      if (resizeRafRef.current !== null) {
        window.cancelAnimationFrame(resizeRafRef.current);
        resizeRafRef.current = null;
        cancelledResizeRef.current = true;
      }
    };
  }, [scheduleResize]);

  return { hasText, textRef, flushText, commitLocalText };
}
