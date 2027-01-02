// 输入舱：排队胶囊、待发图片、自动增高的输入框、@ 文件提及与底部工具栏。

import { memo, useCallback, useEffect, useId, useRef, useState, type RefObject } from "react";
import { ImageAttachments } from "../../components/controls";
import { hasBlockingOverlay, useCompositionGuard } from "../../components/keys";
import { setPermission } from "../../state/actions";
import { capabilities } from "../../state/connection";
import { VENDOR_NAME } from "../../lib/format";
import { usePendingModel } from "../../state/modelSwitch";
import { usePrefs } from "../../state/prefs";
import { usePendingQueue } from "../../state/pendingSends";
import { useQueueHeld } from "../../state/queueMeta";
import { isInteractive } from "../../state/reconnectGrace";
import { isBusy, useModels, useQueue } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Draft, PermissionMode, Session } from "../../state/types";
import { clearComposerInsert, draftOf, openLightbox, setDraft } from "../../state/ui";
import { useDismiss } from "../hooks";
import { ComposerToolbar, sameComposerSession } from "./ComposerActions";
import { useComposerAttachments, useProcessingImages } from "./composerImages";
import {
  applyAtMention,
  detectAtMention,
  FileMentionPopover,
  type MentionMatch,
  mentionOptionId,
  useFileMentionResults,
} from "./FileMentionPopover";
import { type AgentSelection } from "./ModelMenu";
import { QueueTray, useComposerQueue } from "./QueueTray";
import { useComposerDraft, useComposerHeightDrag } from "./useComposerDraft";
import { useComposerSubmit } from "./useComposerSubmit";
import styles from "./Composer.module.css";

type FirstMessage = {
  choice: AgentSelection & { id: string; permission: PermissionMode };
  ready: boolean;
  onChoose: (choice: AgentSelection) => void;
  onPermission: (permission: PermissionMode) => void;
  onSend: (draft: Draft) => Promise<boolean>;
};

function isBlockingOverlayOpen(): boolean {
  const state = useMesh.getState();
  return Boolean(
    state.dialog ||
    state.lightbox ||
    document.querySelector('[data-fullscreen-overlay], [role="dialog"], [role="alertdialog"]'),
  );
}

function hasVisibleDecisionDock(): boolean {
  const dock = document.querySelector("[data-decision-dock]");
  if (!(dock instanceof HTMLElement)) return false;
  if (dock.hidden || dock.closest("[hidden], [inert]")) return false;
  const cs = window.getComputedStyle(dock);
  return cs.display !== "none" && cs.visibility !== "hidden";
}

function shouldKeepCurrentFocus(inputEl: HTMLTextAreaElement | null): boolean {
  const active = document.activeElement;
  if (!(active instanceof HTMLElement) || active === document.body || active === inputEl) {
    return false;
  }
  if (
    active.matches('input, textarea, [role="searchbox"], [contenteditable="true"]') ||
    active.isContentEditable
  ) {
    return true;
  }
  return Boolean(
    active.closest(
      'aside, [role="search"], [role="dialog"], [role="alertdialog"], [aria-modal="true"], [data-mesh-popover]',
    ),
  );
}

/** 桌面端看消息时不用再点回输入框：点过消息区就把光标还回去；选中文字时不动，开始打字再聚焦。 */
function useTypingFocus(inputRef: RefObject<HTMLTextAreaElement | null>, enabled: boolean) {
  useEffect(() => {
    if (!enabled) return;
    const focusHere = () => {
      if (isBlockingOverlayOpen() || hasBlockingOverlay()) return;
      if (shouldKeepCurrentFocus(inputRef.current)) return;
      inputRef.current?.focus({ preventScroll: true });
    };
    let frame = 0;
    const onClick = (e: MouseEvent) => {
      // 键盘触发的点击 detail 为 0，焦点留在原按钮上。
      if (e.detail === 0 || !(e.target instanceof Element)) return;
      if (!e.target.closest("[data-chat-flow]")) return;
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        // 有待答的提问时数字键要留给选项，等真正打字再聚焦。
        if (window.getSelection()?.isCollapsed !== false && !hasVisibleDecisionDock()) focusHere();
      });
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.key.length !== 1 || e.metaKey || e.ctrlKey || e.altKey) return;
      if (e.key === " " && document.activeElement?.matches("button, a, summary, [role]")) return;
      if (/^[1-9]$/.test(e.key) && hasVisibleDecisionDock()) return;
      focusHere();
    };
    document.addEventListener("click", onClick);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      cancelAnimationFrame(frame);
      document.removeEventListener("click", onClick);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [inputRef, enabled]);
}

export const Composer = memo(
  function Composer(
    props:
      | { session: Session; start?: never; onSent?: () => void }
      | { start: FirstMessage; session?: never; onSent?: () => void },
  ) {
    const session = props.session ?? props.start.choice;
    const sid = session.id;
    const hubId = useMesh((s) => s.hubId);
    const storeDraft = useMesh((s) => s.drafts[sid]);
    const draftImages = storeDraft?.images ?? draftOf(sid).images;
    const processingImages = useProcessingImages(hubId, sid);
    const focusTick = useMesh((s) => s.focusTick);
    const composerInsert = useMesh((s) => s.composerInsert);
    const interactive = useMesh(isInteractive);
    const queue = useQueue(sid);
    const queueHeld = useQueueHeld(sid);
    const hasQueue = usePendingQueue(sid).length > 0 || queue.length > 0;
    const models = useModels(session.provider);
    const sendKey = usePrefs((s) => s.sendKey);
    const setPrefs = usePrefs((s) => s.set);
    const hasKeyboard = capabilities().hasHardwareKeyboard;
    const archived = props.session?.archived ?? false;
    const ready = props.start?.ready ?? true;
    const [focused, setFocused] = useState(false);
    const [modelOpen, setModelOpen] = useState(false);
    const [mention, setMention] = useState<MentionMatch | null>(null);
    const composingRef = useRef(false);
    const preComposeValueRef = useRef<string | null>(null);
    const mentionPointerRef = useRef(false);
    const mentionPointerTimerRef = useRef<number | null>(null);
    const boxRef = useRef<HTMLDivElement>(null);
    const ime = useCompositionGuard();
    const input = useRef<HTMLTextAreaElement>(null);
    const file = useRef<HTMLInputElement>(null);
    const modelRef = useRef<HTMLDivElement>(null);
    const modelBtnRef = useRef<HTMLButtonElement>(null);
    const mentionListId = useId();
    const prevModelOpenRef = useRef(false);
    const clearMentionPointer = useCallback(() => {
      mentionPointerRef.current = false;
      if (mentionPointerTimerRef.current !== null) {
        window.clearTimeout(mentionPointerTimerRef.current);
        mentionPointerTimerRef.current = null;
      }
    }, []);
    const markMentionPointer = useCallback(() => {
      mentionPointerRef.current = true;
      if (mentionPointerTimerRef.current !== null) {
        window.clearTimeout(mentionPointerTimerRef.current);
      }
      // 兜底覆盖 iOS Safari touchstart -> touchend -> blur(relatedTarget=null) -> click 链路，防止提前卸载弹层。
      mentionPointerTimerRef.current = window.setTimeout(() => {
        mentionPointerTimerRef.current = null;
        mentionPointerRef.current = false;
      }, 350);
    }, []);
    const closeModel = useCallback(() => setModelOpen(false), []);
    const closeMention = useCallback(() => {
      clearMentionPointer();
      setMention(null);
    }, [clearMentionPointer]);
    useDismiss(modelRef, modelOpen, closeModel);
    const {
      hasText,
      textRef,
      flushText,
      commitLocalText,
      clearAfterSend,
      suppressPostSendGhost,
      disarmPostSendGuard,
    } = useComposerDraft({
      sid,
      hubId,
      storeDraft,
      inputRef: input,
      isNewChat: Boolean(props.start),
      onExternalTextChange: closeMention,
    });

    const busy = isBusy(props.session);
    const pendingModel = usePendingModel(props.start ? null : sid);
    const activeModel = pendingModel?.model ?? session.model;
    const activeEffort = pendingModel ? pendingModel.effort : session.effort;
    const activeFast = pendingModel ? pendingModel.fast : session.fast;
    const activeThinking = pendingModel ? pendingModel.thinking : session.thinking;
    const activeContextTier = pendingModel ? pendingModel.context_tier : session.context_tier;
    const nativeSteer = useMesh(
      (s) => s.providers.find((p) => p.kind === session.provider)?.native_steer,
    );
    const canSteer = Boolean(!props.start && nativeSteer && props.session?.status === "running");
    const model = models.find((m) => m.id === activeModel);
    const shortModelName = model?.label ?? activeModel;
    const imagesOk = model?.supports_image ?? true;
    const imageCount = draftImages.length + processingImages;
    const hasInput = hasText || imageCount > 0;
    const canMention = Boolean(!props.start && !archived && props.session?.cwd);
    const showMention = Boolean(canMention && mention);
    useDismiss(boxRef, showMention, closeMention);
    const mentionState = useFileMentionResults(sid, mention, showMention);

    const focusInput = useCallback(() => {
      const el = input.current;
      if (!el || archived || document.activeElement === el) return;
      el.focus({ preventScroll: true });
      const end = el.value.length;
      el.setSelectionRange(end, end);
    }, [archived]);

    useEffect(() => {
      setModelOpen(false);
      closeMention();
      composingRef.current = false;
      ime.reset();
      return () => {
        clearMentionPointer();
        composingRef.current = false;
        ime.reset();
      };
    }, [sid, ime.reset, closeMention, clearMentionPointer]);

    useEffect(() => {
      const wasOpen = prevModelOpenRef.current;
      prevModelOpenRef.current = modelOpen;
      if (wasOpen && !modelOpen && hasKeyboard && !archived) {
        const active = document.activeElement;
        if (!active || active === document.body) {
          modelBtnRef.current?.focus({ preventScroll: true });
        }
      }
    }, [modelOpen, hasKeyboard, archived]);

    useEffect(() => {
      if (!interactive) setModelOpen(false);
    }, [interactive]);

    useEffect(() => {
      if (!composerInsert || composerInsert.sessionId !== sid) return;
      if (archived) {
        clearComposerInsert(composerInsert.tick);
        return;
      }
      flushText(sid, input.current?.value ?? textRef.current, hubId);
      const latest = draftOf(sid);
      const sep = latest.text && !/\s$/.test(latest.text) ? " " : "";
      const next = { ...latest, text: `${latest.text}${sep}${composerInsert.text}` };
      closeMention();
      setDraft(sid, next);
      clearComposerInsert(composerInsert.tick);
    }, [composerInsert, sid, hubId, archived, flushText, closeMention]);

    useTypingFocus(input, hasKeyboard && !archived);

    const prevFocusTickRef = useRef(focusTick);
    const pendingFocusRafRef = useRef<number | null>(null);

    // 桌面端切会话自动聚焦：避开弹窗、搜索框、其他输入框、侧栏与展开态决策停靠卡。
    useEffect(() => {
      if (!hasKeyboard || archived) return;
      if (isBlockingOverlayOpen() || hasVisibleDecisionDock()) return;
      if (shouldKeepCurrentFocus(input.current)) return;
      focusInput();
    }, [sid, hasKeyboard, archived, focusInput]);

    // 用户显式触发聚焦（快捷填充 / 引用到输入框）：若预览全屏浮层尚未卸载完则短暂延迟到关闭后补焦。
    useEffect(() => {
      if (pendingFocusRafRef.current !== null) {
        window.cancelAnimationFrame(pendingFocusRafRef.current);
        pendingFocusRafRef.current = null;
      }
      if (focusTick === prevFocusTickRef.current) return;
      prevFocusTickRef.current = focusTick;
      if (archived) return;
      if (!isBlockingOverlayOpen()) {
        focusInput();
        return;
      }
      let attempts = 0;
      const waitForOverlayClose = () => {
        pendingFocusRafRef.current = null;
        if (!isBlockingOverlayOpen()) {
          focusInput();
          return;
        }
        attempts += 1;
        if (attempts < 12) {
          pendingFocusRafRef.current = window.requestAnimationFrame(waitForOverlayClose);
        }
      };
      pendingFocusRafRef.current = window.requestAnimationFrame(waitForOverlayClose);
      return () => {
        if (pendingFocusRafRef.current !== null) {
          window.cancelAnimationFrame(pendingFocusRafRef.current);
          pendingFocusRafRef.current = null;
        }
      };
    }, [focusTick, sid, archived, focusInput]);

    const returnFocusFromQueue = useCallback(() => {
      if (!hasKeyboard || archived) return;
      if (isBlockingOverlayOpen() || hasVisibleDecisionDock()) return;
      focusInput();
    }, [hasKeyboard, archived, focusInput]);

    const syncDraftFromDom = (value: string, forceFlush = false) => {
      if (value !== textRef.current) {
        commitLocalText(value, forceFlush);
      } else if (forceFlush) {
        flushText(sid, value, hubId);
      }
    };

    const syncMention = useCallback(
      (value: string, cursor: number | null) => {
        if (!canMention || cursor === null) {
          setMention(null);
          return;
        }
        setMention(detectAtMention(value, cursor));
      },
      [canMention],
    );

    const pickMention = useCallback(
      (path: string) => {
        const el = input.current;
        if (!mention || !el) return;
        const { nextText, nextCursor } = applyAtMention(el.value, mention, path);
        el.value = nextText;
        el.setSelectionRange(nextCursor, nextCursor);
        commitLocalText(nextText, true);
        closeMention();
        el.focus({ preventScroll: true });
      },
      [mention, commitLocalText, closeMention],
    );

    const { sendQueuedItem, editQueuedItem, returnQueuedItem, resumeHeldQueue, isQueueItemBusy } =
      useComposerQueue(sid, returnFocusFromQueue);

    const canSend = !archived && interactive && ready && hasInput && (imagesOk || imageCount === 0);

    const { sending, stopCooling, sendCooling, submit, stopFromClick, onKeyDown } =
      useComposerSubmit({
        sid,
        provider: session.provider,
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
        queueHeld,
        inputRef: input,
        textRef,
        composingRef,
        shouldIgnoreImeKeyDown: ime.shouldIgnoreKeyDown,
        flushText,
        clearAfterSend,
        disarmPostSendGuard,
        syncDraftFromDom,
        focusInput,
        showMention,
        mention,
        mentionMatches: mentionState.matches,
        mentionResultQuery: mentionState.resultQuery,
        mentionActiveIndex: mentionState.activeIndex,
        setMentionActiveIndex: mentionState.setActiveIndex,
        pickMention,
        closeMention,
        modelOpen,
        closeModel,
        sendQueuedItem,
        onStartSend: props.start?.onSend,
        onSent: props.onSent,
      });

    const {
      dropping,
      picking,
      openPicker,
      onInputChange,
      onPaste,
      onDragOver,
      onDragLeave,
      onDrop,
      removeImage,
    } = useComposerAttachments({
      sid,
      hubId,
      archived,
      imagesOk,
      modelName: model?.label ?? activeModel,
      inputRef: input,
      fileRef: file,
      textRef,
      flushText,
      commitLocalText,
      onTextReplaced: closeMention,
    });
    const dragHeight = useComposerHeightDrag(input, boxRef, (inputMin) => setPrefs({ inputMin }));

    const boxClass = [
      styles.box,
      hasQueue ? styles.boxWithQueue : "",
      focused ? styles.focus : "",
      dropping ? styles.drop : "",
    ]
      .filter(Boolean)
      .join(" ");
    const permDisabled = archived || (!props.start && !interactive);

    return (
      <>
        <QueueTray
          sessionId={sid}
          queue={queue}
          held={queueHeld}
          interactive={interactive}
          archived={archived}
          isBusy={isQueueItemBusy}
          onSendNow={!archived && interactive ? sendQueuedItem : undefined}
          onEdit={editQueuedItem}
          onReturn={returnQueuedItem}
          onResume={resumeHeldQueue}
          onReturnFocus={returnFocusFromQueue}
        />
        <div
          ref={boxRef}
          className={boxClass}
          data-empty={!hasInput}
          onDragOver={onDragOver}
          onDragLeave={onDragLeave}
          onDrop={onDrop}
        >
          {showMention && mention ? (
            <FileMentionPopover
              listboxId={mentionListId}
              query={mention.query}
              matches={mentionState.matches}
              partial={mentionState.partial}
              loading={mentionState.loading}
              activeIndex={mentionState.activeIndex}
              onHoverIndex={mentionState.setActiveIndex}
              onSelect={pickMention}
              onDismiss={closeMention}
              onInteractStart={markMentionPointer}
            />
          ) : null}
          <div
            className={styles.grip}
            title="拖动调整输入框高度"
            onPointerDown={dragHeight}
            onDoubleClick={() => setPrefs({ inputMin: 0 })}
          />
          <ImageAttachments
            images={draftImages}
            processing={processingImages}
            align="composer"
            onOpen={openLightbox}
            onRemove={removeImage}
          />
          <div className={styles.grow}>
            <textarea
              ref={input}
              rows={1}
              disabled={archived}
              role={showMention ? "combobox" : undefined}
              aria-expanded={showMention ? true : undefined}
              aria-controls={showMention ? mentionListId : undefined}
              aria-autocomplete={showMention ? "list" : undefined}
              aria-activedescendant={
                showMention && mentionState.matches[mentionState.activeIndex]
                  ? mentionOptionId(mentionListId, mentionState.activeIndex)
                  : undefined
              }
              enterKeyHint={hasKeyboard && sendKey === "enter" ? "send" : "enter"}
              defaultValue={textRef.current}
              placeholder={
                archived ? "已归档，恢复后可继续" : `发消息给 ${VENDOR_NAME[session.provider]}`
              }
              onChange={(e) => {
                if (suppressPostSendGhost(e.target.value, "change", !hasKeyboard)) return;
                commitLocalText(e.target.value);
                if (!composingRef.current) {
                  syncMention(e.target.value, e.target.selectionStart);
                }
              }}
              onClick={(e) => syncMention(e.currentTarget.value, e.currentTarget.selectionStart)}
              onSelect={(e) => {
                if (!composingRef.current) {
                  syncMention(e.currentTarget.value, e.currentTarget.selectionStart);
                }
              }}
              onCompositionStart={(e) => {
                composingRef.current = true;
                preComposeValueRef.current = e.currentTarget.value;
                ime.onCompositionStart();
                setMention(null);
              }}
              onCompositionEnd={(e) => {
                composingRef.current = false;
                const prevValue = preComposeValueRef.current;
                preComposeValueRef.current = null;
                ime.onCompositionEnd(e);
                const nextValue = e.currentTarget.value;
                if (suppressPostSendGhost(nextValue, "composition", !hasKeyboard)) return;
                syncDraftFromDom(nextValue, true);
                if (e.data.length > 0 || (prevValue !== null && nextValue !== prevValue)) {
                  syncMention(nextValue, e.currentTarget.selectionStart);
                }
              }}
              onKeyDown={onKeyDown}
              onPaste={(e) => {
                disarmPostSendGuard();
                onPaste(e);
              }}
              onFocus={() => setFocused(true)}
              onBlur={(e) => {
                composingRef.current = false;
                setFocused(false);
                const next = e.relatedTarget;
                const intoMention =
                  mentionPointerRef.current ||
                  (next instanceof Element && Boolean(next.closest("[data-file-mention]")));
                if (!intoMention) closeMention();
                if (suppressPostSendGhost(e.currentTarget.value, "blur", false)) return;
                syncDraftFromDom(e.currentTarget.value, true);
              }}
            />
          </div>
          <ComposerToolbar
            session={session}
            models={models}
            activeModel={activeModel}
            activeEffort={activeEffort}
            activeFast={activeFast}
            activeThinking={activeThinking}
            activeContextTier={activeContextTier}
            shortModelName={shortModelName}
            modelDisplayName={model?.label ?? activeModel}
            imagesOk={imagesOk}
            picking={picking}
            archived={archived}
            busy={busy}
            interactive={interactive}
            hasInput={hasInput}
            canSend={canSend}
            sending={sending}
            stopCooling={stopCooling}
            sendCooling={sendCooling}
            canSteer={canSteer}
            sendKey={sendKey}
            hasKeyboard={hasKeyboard}
            permDisabled={permDisabled}
            modelOpen={modelOpen}
            inputRef={input}
            fileRef={file}
            modelRef={modelRef}
            modelBtnRef={modelBtnRef}
            onOpenPicker={() => {
              closeMention();
              openPicker();
            }}
            onInputChange={onInputChange}
            onToggleModel={() => {
              closeMention();
              setModelOpen((v) => !v);
            }}
            onCloseModel={closeModel}
            onChooseModel={props.start?.onChoose}
            onTogglePermission={(next) => {
              if (props.start) props.start.onPermission(next);
              else void setPermission(sid, next);
            }}
            onStop={stopFromClick}
            onSend={() => {
              void submit(canSteer, true);
              if (hasKeyboard) focusInput();
            }}
          />
        </div>
      </>
    );
  },
  (prev, next) =>
    prev.onSent === next.onSent &&
    prev.start === next.start &&
    sameComposerSession(prev.session, next.session),
);
