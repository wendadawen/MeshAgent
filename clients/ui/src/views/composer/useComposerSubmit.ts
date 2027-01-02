// 输入舱提交、停止中断、空框回车立即发送队首与键盘事件编排 Hook（从 Composer.tsx 拆出保持主组件精简）。

import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type KeyboardEvent,
  type RefObject,
} from "react";
import { tapFeedback } from "../../components/haptics";
import { shouldIgnoreImeKeyDown } from "../../components/keys";
import { interrupt, send } from "../../state/actions";
import type { SendKey } from "../../state/prefs";
import { usePendingQueue } from "../../state/pendingSends";
import type { Draft, ImageAttachment, QueuedMessage } from "../../state/types";
import { draftOf, setDraft } from "../../state/ui";
import { sentTexts } from "../../state/sentTexts";
import { useActionCooldown } from "./ComposerActions";
import { hasProcessingImages, takeProcessingImages } from "./composerImages";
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
  flushText: (sid?: string, nextText?: string, expectedHub?: string | null) => void;
  clearAfterSend: (sentText: string, opts: { blurInput: boolean; resetIme: boolean }) => void;
  disarmPostSendGuard: () => void;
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
  onStartSend?: (
    draft: Draft,
    takeImages?: () => Promise<ImageAttachment[]> | null,
  ) => Promise<boolean>;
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
    flushText,
    clearAfterSend,
    disarmPostSendGuard,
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
  const recallRef = useRef<{ at: number; text: string } | null>(null);

  useEffect(() => {
    lastSubmittedDraftRef.current = null;
    recallRef.current = null;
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
    const processing = hasProcessingImages(sid);
    let current = draftOf(sid);
    const hasImages = current.images.length > 0 || processing;
    const liveInput = current.text.trim().length > 0 || hasImages;
    if (archived || !interactive || !ready || !liveInput || (!imagesOk && hasImages)) return;
    closeMention();
    closeModel();
    if (fromClick && !hasKeyboard) tapFeedback();
    const wasComposing = composingRef.current;
    composingRef.current = false;
    const clearOpts = { blurInput: !hasKeyboard, resetIme: wasComposing };
    // 仅拦同条草稿的重复连击；点击发送额外加 500ms 防双击保护，新输入的 Enter 提交不受阻。
    if (onStartSend ? sendingRef.current : lastSubmittedDraftRef.current === current) return;
    // 只有图片、没写过字时还没有草稿条目；先建好，发送失败才有地方放回。
    if (processing && current.images.length === 0 && !current.text) {
      setDraft(sid, current);
      current = draftOf(sid);
    }
    if (onStartSend) {
      sendingRef.current = true;
      setSending(true);
      try {
        const pending = onStartSend(
          current,
          processing ? () => takeProcessingImages(sid) : undefined,
        );
        if (draftOf(sid).text === "") clearAfterSend(current.text, clearOpts);
        await pending;
      } finally {
        sendingRef.current = false;
        setSending(false);
      }
      return;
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
      if (!hasKeyboard) tapFeedback();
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

  /** 空框按 ↑ 调出上一条发过的消息，没改动前继续按可往更早翻，↓ 往回翻到空。 */
  const recallSent = (e: KeyboardEvent<HTMLTextAreaElement>): boolean => {
    const dir = e.key === "ArrowUp" ? 1 : e.key === "ArrowDown" ? -1 : 0;
    if (!dir || onStartSend || archived) return false;
    if (e.shiftKey || e.altKey || e.metaKey || e.ctrlKey) return false;
    const el = e.currentTarget;
    const cur = recallRef.current;
    const walking = cur !== null && el.value === cur.text && el.selectionStart === el.value.length;
    if (!walking && (el.value !== "" || dir < 0)) return false;
    const images = draftOf(sid).images;
    const sent = sentTexts(sid);
    const at = (walking ? cur.at : -1) + dir;
    const text = at < 0 ? "" : sent[at];
    if (text === undefined) return walking;
    e.preventDefault();
    recallRef.current = at < 0 ? null : { at, text };
    setDraft(sid, { text, images });
    return true;
  };

  const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (e.defaultPrevented) return;
    if (shouldIgnoreImeKeyDown(e)) return;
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
    if (recallSent(e)) return;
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
    if (current.text.trim() || current.images.length > 0 || hasProcessingImages(sid)) {
      // Enter 始终保持一致行为（支持插话则插话）；副快捷键仅让本条消息进排队，绝不偷偷反转下一次 Enter。
      void submit(wantsAltMode ? false : canSteer);
    } else if (
      current.text.length === 0 &&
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
