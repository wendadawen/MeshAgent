// 输入舱提交、停止中断、空框回车立即发送队首与键盘事件编排 Hook（从 Composer.tsx 拆出保持主组件精简）。

import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type RefObject,
} from "react";
import { interrupt, send } from "../../state/actions";
import type { SendKey } from "../../state/prefs";
import { usePendingQueue } from "../../state/pendingSends";
import type { Draft, QueuedMessage } from "../../state/types";
import { draftOf, setDraft } from "../../state/ui";
import { useActionCooldown } from "./ComposerActions";
import { imagesSettled, takeProcessingImages } from "./composerImages";
import { handleMentionKeyDown, type MentionMatch } from "./FileMentionPopover";
import type { FileSearchMatch } from "../../state/types";

export function useComposerSubmit(opts: {
  sid: string;
  provider: string;
  hubId: string | null;
  archived: boolean;
  interactive: boolean;
  ready: boolean;
  busy: boolean;
  canSteer: boolean;
  imagesOk: boolean;
  sendKey: SendKey;
  hasKeyboard: boolean;
  queue: readonly QueuedMessage[];
  queueHeld?: boolean;
  inputRef: RefObject<HTMLTextAreaElement | null>;
  textRef: RefObject<string>;
  composingRef: RefObject<boolean>;
  shouldIgnoreImeKeyDown: (e: KeyboardEvent<HTMLTextAreaElement>) => boolean;
  flushText: (sid?: string, nextText?: string, expectedHub?: string | null) => void;
  clearAfterSend: (sentText: string, opts: { blurInput: boolean; resetIme: boolean }) => void;
  disarmPostSendGuard: () => void;
  syncDraftFromDom: (value: string, forceFlush?: boolean) => void;
  focusInput: () => void;
  showMention: boolean;
  mention: MentionMatch | null;
  mentionMatches: readonly FileSearchMatch[];
  mentionResultQuery: string | null;
  mentionActiveIndex: number;
  setMentionActiveIndex: (fn: (idx: number) => number) => void;
  pickMention: (path: string) => void;
  closeMention: () => void;
  modelOpen: boolean;
  closeModel: () => void;
  sendQueuedItem: (item: QueuedMessage) => void;
  onStartSend?: (draft: Draft) => Promise<boolean>;
  onSent?: () => void;
}) {
  const {
    sid,
    provider,
    hubId,
    archived,
    interactive,
    ready,
    busy,
    canSteer,
    imagesOk,
    sendKey,
    hasKeyboard,
    queue,
    queueHeld = false,
    inputRef,
    textRef,
    composingRef,
    shouldIgnoreImeKeyDown,
    flushText,
    clearAfterSend,
    disarmPostSendGuard,
    syncDraftFromDom,
    focusInput,
    showMention,
    mention,
    mentionMatches,
    mentionResultQuery,
    mentionActiveIndex,
    setMentionActiveIndex,
    pickMention,
    closeMention,
    modelOpen,
    closeModel,
    sendQueuedItem,
    onStartSend,
    onSent,
  } = opts;

  const [sending, setSending] = useState(false);
  const sendingRef = useRef(false);
  const cooldownKey = `${sid}:${provider}`;
  const stopCooldown = useActionCooldown(cooldownKey);
  const sendCooldown = useActionCooldown(cooldownKey);
  const lastSubmittedDraftRef = useRef<Draft | null>(null);

  useEffect(() => {
    lastSubmittedDraftRef.current = null;
  }, [sid]);

  // 第二次回车比 Hub 的排队确认来得早：记下来，队首一到就立即发送。
  const confirming = usePendingQueue(sid).length > 0;
  const [sendHeadFor, setSendHeadFor] = useState<string | null>(null);
  const head = queue[0];
  useEffect(() => {
    if (sendHeadFor === null || (sendHeadFor === sid && !head && confirming)) return;
    setSendHeadFor(null);
    if (sendHeadFor === sid && head) sendQueuedItem(head);
  }, [sendHeadFor, sid, head, confirming, sendQueuedItem]);

  const submit = async (inline = canSteer, fromClick = false) => {
    if (fromClick && sendCooldown.isCooling()) return;
    flushText(sid, inputRef.current?.value ?? textRef.current, hubId);
    const settled = imagesSettled(sid);
    let current = draftOf(sid);
    const hasImages = current.images.length > 0 || settled !== undefined;
    const liveInput = current.text.trim().length > 0 || hasImages;
    if (archived || !interactive || !ready || !liveInput || (!imagesOk && hasImages)) return;
    closeMention();
    closeModel();
    const wasComposing = composingRef.current;
    composingRef.current = false;
    const clearOpts = { blurInput: !hasKeyboard, resetIme: wasComposing };
    if (onStartSend) {
      if (sendingRef.current) return;
      sendingRef.current = true;
      setSending(true);
      try {
        // 首条消息要先建会话，图片放进草稿后自动接着发。
        if (settled) {
          await settled;
          current = draftOf(sid);
        }
        const pending = onStartSend(current);
        if (draftOf(sid).text === "") clearAfterSend(current.text, clearOpts);
        await pending;
      } finally {
        sendingRef.current = false;
        setSending(false);
      }
      return;
    }
    // 仅拦同条草稿的重复连击；点击发送额外加 500ms 防双击保护，新输入的 Enter 提交不受阻。
    if (lastSubmittedDraftRef.current === current) return;
    // 只有图片、没写过字时还没有草稿条目；先建好，发送失败才有地方放回。
    if (settled && current.images.length === 0 && !current.text) {
      setDraft(sid, current);
      current = draftOf(sid);
    }
    const images = takeProcessingImages(sid) ?? current.images;
    lastSubmittedDraftRef.current = current;
    if (fromClick) sendCooldown.trigger();
    const pending = send(sid, current.text, images, inline, current);
    if (draftOf(sid).text === "") clearAfterSend(current.text, clearOpts);
    onSent?.();
    try {
      await pending;
    } finally {
      if (lastSubmittedDraftRef.current === current) lastSubmittedDraftRef.current = null;
    }
  };

  const stopNow = useCallback(
    (fromClick = false) => {
      if (
        stopCooldown.isCooling() ||
        (fromClick && sendCooldown.isCooling()) ||
        !interactive ||
        archived
      ) {
        return;
      }
      stopCooldown.trigger();
      void interrupt(sid);
      if (hasKeyboard) focusInput();
    },
    [
      stopCooldown.isCooling,
      sendCooldown.isCooling,
      stopCooldown.trigger,
      interactive,
      archived,
      sid,
      hasKeyboard,
      focusInput,
    ],
  );
  const stopFromClick = useCallback(() => stopNow(true), [stopNow]);

  const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.defaultPrevented) return;
    if (shouldIgnoreImeKeyDown(e)) return;
    composingRef.current = false;
    if (e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey) {
      disarmPostSendGuard();
    }
    // 分层 Esc：先关 @ 提及菜单 → 再关模型菜单 → 最后中断正在运行的会话。
    if (e.key === "Escape") {
      if (showMention) {
        e.preventDefault();
        closeMention();
        return;
      }
      if (modelOpen) {
        e.preventDefault();
        closeModel();
        return;
      }
      if (busy && !archived && interactive && !stopCooldown.cooling) {
        e.preventDefault();
        stopNow();
      }
      return;
    }
    if (showMention && mention) {
      if (e.repeat && (e.key === "Enter" || e.key === "Tab")) {
        e.preventDefault();
        return;
      }
      if (mentionResultQuery === mention.query) {
        if (
          handleMentionKeyDown(
            e,
            mentionMatches,
            mentionActiveIndex,
            setMentionActiveIndex,
            pickMention,
          )
        ) {
          return;
        }
      } else if (
        !e.shiftKey &&
        !e.altKey &&
        (e.key === "Enter" ||
          (!e.metaKey &&
            !e.ctrlKey &&
            (e.key === "Tab" || e.key === "ArrowUp" || e.key === "ArrowDown")))
      ) {
        // 防抖或检索未完成时拦截 Enter（含 sendKey:"mod" 的 Cmd/Ctrl+Enter）/Tab/方向键，避免误发未补全 @query。
        e.preventDefault();
        return;
      }
    }
    // macOS WKWebView 取消中文组词时可能漏发 compositionend，收到非组词键事件立即自愈。
    syncDraftFromDom(e.currentTarget.value);
    if (e.key !== "Enter" || !hasKeyboard || e.repeat) return;
    const mod = e.metaKey || e.ctrlKey;
    const wantsAltMode =
      canSteer &&
      (sendKey === "enter" ? mod && !e.shiftKey && !e.altKey : mod && e.shiftKey && !e.altKey);
    const wantsSend =
      sendKey === "mod" ? mod && !e.shiftKey && !e.altKey : !mod && !e.shiftKey && !e.altKey;
    if (!wantsSend && !wantsAltMode) return;
    e.preventDefault();
    flushText(sid, e.currentTarget.value, hubId);
    const current = draftOf(sid);
    if (current.text.trim().length > 0 || current.images.length > 0) {
      // Enter 始终保持一致行为（支持插话则插话）；副快捷键仅让本条消息进排队，绝不偷偷反转下一次 Enter。
      void submit(wantsAltMode ? false : canSteer);
    } else if (
      current.text.length === 0 &&
      current.images.length === 0 &&
      !wantsAltMode &&
      !onStartSend &&
      !archived &&
      interactive &&
      !queueHeld &&
      (head || confirming)
    ) {
      // 空框回车：立即发送队首消息，可以打断当前轮次；长按重复已在上面拦住。
      setSendHeadFor(sid);
    }
  };

  return {
    sending,
    stopCooling: stopCooldown.cooling,
    sendCooling: sendCooldown.cooling,
    submit,
    stopFromClick,
    onKeyDown,
  };
}
