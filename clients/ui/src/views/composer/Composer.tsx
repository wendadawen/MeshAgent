// 输入舱：排队胶囊、待发图片、自动增高的输入框、模型 / 权限 / 发送按钮。

import {
  memo,
  useCallback,
  useEffect,
  useRef,
  useState,
  type ClipboardEvent,
  type DragEvent,
  type KeyboardEvent,
} from "react";
import { Icon, VendorMark } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { useCompositionGuard } from "../../components/keys";
import { interrupt, send, sendQueuedNow, setPermission } from "../../state/actions";
import { capabilities } from "../../state/connection";
import { modelLabel, VENDOR_NAME } from "../../state/format";
import { usePendingModel } from "../../state/modelSwitch";
import { usePrefs } from "../../state/prefs";
import { useQueueHeld } from "../../state/queueMeta";
import { isInteractive } from "../../state/reconnectGrace";
import { isBusy, useModels, useQueue } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Draft, PermissionMode, Session } from "../../state/types";
import {
  clearComposerInsert,
  draftOf,
  FILE_MENTION_DRAG_MIME,
  insertToComposer,
  setDraft,
} from "../../state/ui";
import { clamp, useDismiss, useDragSize } from "../hooks";
import { Attachments } from "./ComposerParts";
import { ComposerActions, sameComposerSession, useActionCooldown } from "./ComposerActions";
import { addComposerImages, insertClipboardTextAndImages } from "./composerImages";
import {
  applyAtMention,
  detectAtMention,
  FileMentionPopover,
  handleMentionKeyDown,
  type MentionMatch,
  useFileMentionResults,
} from "./FileMentionPopover";
import { type AgentSelection, ModelMenu } from "./ModelMenu";
import { QueueTray } from "./QueueTray";
import { useComposerDraft } from "./useComposerDraft";
import { useComposerQueue } from "./useComposerQueue";
import styles from "./Composer.module.css";

type FirstMessage = {
  choice: AgentSelection & { id: string; permission: PermissionMode };
  ready: boolean;
  onChoose: (choice: AgentSelection) => void;
  onPermission: (permission: PermissionMode) => void;
  onSend: (draft: Draft) => Promise<boolean>;
};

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
    const focusTick = useMesh((s) => s.focusTick);
    const composerInsert = useMesh((s) => s.composerInsert);
    const interactive = useMesh(isInteractive);
    const queue = useQueue(sid);
    const queueHeld = useQueueHeld(sid);
    const models = useModels(session.provider);
    const sendKey = usePrefs((s) => s.sendKey);
    const setPrefs = usePrefs((s) => s.set);
    const hasKeyboard = capabilities().hasHardwareKeyboard;
    const archived = props.session?.archived ?? false;
    const ready = props.start?.ready ?? true;
    const [focused, setFocused] = useState(false);
    const [dropping, setDropping] = useState(false);
    const [modelOpen, setModelOpen] = useState(false);
    const [sending, setSending] = useState(false);
    const [modeOverride, setModeOverride] = useState<"steer" | "queue" | null>(null);
    const [mention, setMention] = useState<MentionMatch | null>(null);
    const sendingRef = useRef(false);
    const { cooling: stopCooling, trigger: triggerStopCooldown } = useActionCooldown(
      `${sid}:${session.provider}`,
    );
    const { cooling: sendCooling, trigger: triggerSendCooldown } = useActionCooldown(
      `${sid}:${session.provider}`,
    );
    const lastSubmittedDraftRef = useRef<Draft | null>(null);
    const dragRafRef = useRef<number | null>(null);
    const dragPendingRef = useRef(0);
    const boxRef = useRef<HTMLDivElement>(null);
    const ime = useCompositionGuard();
    const input = useRef<HTMLTextAreaElement>(null);
    const file = useRef<HTMLInputElement>(null);
    const modelRef = useRef<HTMLDivElement>(null);
    const closeModel = useCallback(() => setModelOpen(false), []);
    useDismiss(modelRef, modelOpen, closeModel);
    const { hasText, textRef, flushText, commitLocalText } = useComposerDraft({
      sid,
      hubId,
      storeDraft,
      inputRef: input,
    });

    useEffect(
      () => () => {
        if (dragRafRef.current !== null) window.cancelAnimationFrame(dragRafRef.current);
      },
      [],
    );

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
    const steer = canSteer && (modeOverride ? modeOverride === "steer" : true);
    const model = models.find((m) => m.id === activeModel);
    const shortModelName = model?.label ?? activeModel;
    const imagesOk = model?.supports_image ?? true;
    const hasInput = hasText || draftImages.length > 0;
    const canMention = Boolean(!props.start && !archived && props.session?.cwd);
    const showMention = Boolean(canMention && mention);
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
      setModeOverride(null);
      setMention(null);
      lastSubmittedDraftRef.current = null;
      ime.reset();
      return ime.reset;
    }, [sid, ime.reset]);

    useEffect(() => {
      if (!canSteer && modeOverride !== null) setModeOverride(null);
    }, [canSteer, modeOverride]);

    // 拖拽取消（如按 Escape 或切窗口）可能不触发目标元素的 dragleave/drop，全局监听确保高亮态复位。
    useEffect(() => {
      if (!dropping) return;
      const clearDrop = () => setDropping(false);
      window.addEventListener("dragend", clearDrop);
      window.addEventListener("drop", clearDrop);
      return () => {
        window.removeEventListener("dragend", clearDrop);
        window.removeEventListener("drop", clearDrop);
      };
    }, [dropping]);

    useEffect(() => {
      if (!composerInsert || composerInsert.sessionId !== sid) return;
      flushText(sid, input.current?.value ?? textRef.current, hubId);
      const latest = draftOf(sid);
      const sep = latest.text && !/\s$/.test(latest.text) ? " " : "";
      const next = { ...latest, text: `${latest.text}${sep}${composerInsert.text}` };
      setDraft(sid, next);
      clearComposerInsert(composerInsert.tick);
    }, [composerInsert, sid, hubId, flushText]);

    useEffect(() => {
      if (!hasKeyboard || archived) return;
      const state = useMesh.getState();
      if (state.dialog || state.lightbox) return;
      if (document.querySelector("[data-fullscreen-overlay]")) return;
      focusInput();
    }, [sid, focusTick, hasKeyboard, archived, focusInput]);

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
        setMention(null);
        el.focus({ preventScroll: true });
      },
      [mention, commitLocalText],
    );

    const canSend =
      !archived && interactive && ready && hasInput && (imagesOk || draftImages.length === 0);
    const submit = async (inline = steer, fromClick = false) => {
      if (fromClick && sendCooling) return;
      flushText(sid, input.current?.value ?? textRef.current, hubId);
      const current = draftOf(sid);
      const liveInput = current.text.trim().length > 0 || current.images.length > 0;
      const canSubmit =
        !archived && interactive && ready && liveInput && (imagesOk || current.images.length === 0);
      if (!canSubmit) return;
      setMention(null);
      if (props.start) {
        if (sendingRef.current) return;
        sendingRef.current = true;
        setSending(true);
        try {
          await props.start.onSend(current);
        } finally {
          sendingRef.current = false;
          setSending(false);
        }
        return;
      }
      // 仅拦同条草稿的重复连击；点击发送额外加 500ms 防双击保护，新输入的 Enter 提交不受阻。
      if (lastSubmittedDraftRef.current === current) return;
      lastSubmittedDraftRef.current = current;
      if (fromClick) triggerSendCooldown();
      const pending = send(sid, current.text, current.images, inline, current);
      props.onSent?.();
      try {
        await pending;
      } finally {
        if (lastSubmittedDraftRef.current === current) lastSubmittedDraftRef.current = null;
      }
    };

    const stopNow = useCallback(() => {
      if (stopCooling || !interactive || archived) return;
      triggerStopCooldown();
      void interrupt(sid);
      if (hasKeyboard) focusInput();
    }, [stopCooling, interactive, archived, triggerStopCooldown, sid, hasKeyboard, focusInput]);

    const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
      if (e.defaultPrevented) return;
      if (ime.shouldIgnoreKeyDown(e)) return;
      // 分层 Esc：先关 @ 提及菜单 → 再关模型菜单 → 最后中断正在运行的会话。
      if (e.key === "Escape") {
        if (showMention) {
          e.preventDefault();
          setMention(null);
          return;
        }
        if (modelOpen) {
          e.preventDefault();
          setModelOpen(false);
          return;
        }
        if (busy && !archived && interactive && !stopCooling) {
          e.preventDefault();
          stopNow();
        }
        return;
      }
      if (
        showMention &&
        handleMentionKeyDown(
          e,
          mentionState.matches,
          mentionState.activeIndex,
          mentionState.setActiveIndex,
          pickMention,
        )
      ) {
        return;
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
        if (wantsAltMode) {
          setModeOverride(steer ? "queue" : "steer");
          void submit(!steer);
        } else {
          void submit(steer);
        }
      } else if (wantsAltMode) {
        setModeOverride(steer ? "queue" : "steer");
      } else if (!props.start && !archived && interactive && queue.length > 0) {
        // 输入框为空且已有排队消息时，再按发送键立即发送队首消息（忙态由 Hub 先打断再发）。
        void sendQueuedNow(sid, queue[0]!);
      }
    };

    const addImages = (files: File[]) => {
      flushText(sid, input.current?.value ?? textRef.current, hubId);
      addComposerImages({
        sessionId: sid,
        files,
        allowImages: imagesOk,
        modelName: model?.label ?? activeModel,
      });
    };

    const onPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
      if (archived) return;
      insertClipboardTextAndImages({
        clipboardData: e.clipboardData,
        target: input.current ?? e.currentTarget,
        onText: (v) => commitLocalText(v, true),
        onFiles: addImages,
        preventDefault: () => e.preventDefault(),
      });
    };
    const onDrop = (e: DragEvent) => {
      e.preventDefault();
      setDropping(false);
      if (archived) return;
      const mention = e.dataTransfer.getData(FILE_MENTION_DRAG_MIME);
      if (mention) {
        insertToComposer(sid, mention);
        return;
      }
      addImages(Array.from(e.dataTransfer.files));
    };
    const dragHeight = useDragSize({
      axis: "y",
      sign: -1,
      get: () => input.current?.offsetHeight ?? 0,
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
        setPrefs({ inputMin: clamp(Math.round(h), 0, Math.round(window.innerHeight * 0.6)) });
      },
    });
    const removeImage = useCallback(
      (index: number) => {
        flushText(sid, input.current?.value ?? textRef.current, hubId);
        const cur = draftOf(sid);
        setDraft(sid, { ...cur, images: cur.images.filter((_, j) => j !== index) });
      },
      [sid, hubId, flushText],
    );

    const { sendQueuedItem, editQueuedItem, deleteQueuedItem, resumeHeldQueue } =
      useComposerQueue(sid);

    const boxClass = [
      styles.box,
      queue.length > 0 ? styles.boxWithQueue : "",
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
          onSendNow={!archived && interactive ? sendQueuedItem : undefined}
          onEdit={editQueuedItem}
          onDelete={deleteQueuedItem}
          onResume={resumeHeldQueue}
        />
        <div
          ref={boxRef}
          className={boxClass}
          data-empty={!hasInput}
          onDragOver={(e) => {
            if (
              e.dataTransfer.types.includes("Files") ||
              e.dataTransfer.types.includes(FILE_MENTION_DRAG_MIME)
            ) {
              e.preventDefault();
              setDropping(true);
            }
          }}
          onDragLeave={(e) => {
            if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDropping(false);
          }}
          onDrop={onDrop}
        >
          {showMention && mention ? (
            <FileMentionPopover
              query={mention.query}
              matches={mentionState.matches}
              loading={mentionState.loading}
              activeIndex={mentionState.activeIndex}
              onHoverIndex={mentionState.setActiveIndex}
              onSelect={pickMention}
            />
          ) : null}
          <div
            className={styles.grip}
            title="拖动调整输入框高度"
            onPointerDown={dragHeight}
            onDoubleClick={() => setPrefs({ inputMin: 0 })}
          />
          <Attachments images={draftImages} onRemove={removeImage} />
          <div className={styles.grow}>
            <textarea
              ref={input}
              rows={1}
              disabled={archived}
              enterKeyHint={hasKeyboard && sendKey === "enter" ? "send" : "enter"}
              defaultValue={textRef.current}
              placeholder={
                archived ? "已归档，恢复后可继续" : `发消息给 ${VENDOR_NAME[session.provider]}`
              }
              onChange={(e) => {
                commitLocalText(e.target.value);
                syncMention(e.target.value, e.target.selectionStart);
              }}
              onClick={(e) => syncMention(e.currentTarget.value, e.currentTarget.selectionStart)}
              onCompositionStart={() => {
                ime.onCompositionStart();
                setMention(null);
              }}
              onCompositionEnd={(e) => {
                ime.onCompositionEnd(e);
                syncDraftFromDom(e.currentTarget.value, true);
                syncMention(e.currentTarget.value, e.currentTarget.selectionStart);
              }}
              onKeyDown={onKeyDown}
              onPaste={onPaste}
              onFocus={() => setFocused(true)}
              onBlur={(e) => {
                setFocused(false);
                setMention(null);
                syncDraftFromDom(e.currentTarget.value, true);
              }}
            />
          </div>
          <div className={styles.ctl}>
            <div className={styles.tools}>
              <IconButton
                disabled={archived || !imagesOk}
                title={
                  archived
                    ? "已归档会话"
                    : imagesOk
                      ? "添加图片"
                      : `${model?.label ?? activeModel} 不支持图片`
                }
                onClick={() => file.current?.click()}
              >
                <Icon name="image" size={16} />
              </IconButton>
              <input
                ref={file}
                type="file"
                accept="image/*"
                multiple
                hidden
                onChange={(e) => {
                  addImages(Array.from(e.target.files ?? []));
                  e.target.value = "";
                }}
              />
              <div className={styles.modelAnchor} ref={modelRef}>
                <button
                  type="button"
                  disabled={archived}
                  className={modelOpen ? `${styles.chip} ${styles.chipOn}` : styles.chip}
                  onClick={() => setModelOpen((v) => !v)}
                >
                  <VendorMark kind={session.provider} size="mark" />
                  <span className={styles.chipLabel}>
                    {modelLabel(
                      models,
                      activeModel,
                      activeEffort,
                      activeFast,
                      activeThinking,
                      activeContextTier,
                    )}
                  </span>
                  <span className={styles.chipLabelShort}>{shortModelName}</span>
                  <Icon name="chevD" size={12} />
                </button>
                {modelOpen && !archived ? (
                  <ModelMenu
                    session={session}
                    busy={busy}
                    onChoose={props.start?.onChoose}
                    onClose={closeModel}
                  />
                ) : null}
              </div>
              <button
                type="button"
                disabled={permDisabled}
                className={
                  session.permission === "ask"
                    ? `${styles.chip} ${styles.perm} ${styles.chipAsk}`
                    : `${styles.chip} ${styles.perm}`
                }
                aria-label={
                  session.permission === "ask"
                    ? "当前权限：需审批，点击切换全自动"
                    : "当前权限：全自动，点击切换需审批"
                }
                title={session.permission === "ask" ? "需审批" : "全自动"}
                onMouseDown={(e) => {
                  if (hasKeyboard) e.preventDefault();
                }}
                onClick={() => {
                  const next = session.permission === "ask" ? "auto" : "ask";
                  if (props.start) props.start.onPermission(next);
                  else void setPermission(sid, next);
                }}
              >
                <Icon name={session.permission === "ask" ? "shield" : "bolt"} size={14} />
                <span className={styles.permLabel}>
                  {session.permission === "ask" ? "需审批" : "全自动"}
                </span>
              </button>
            </div>
            <ComposerActions
              busy={busy}
              archived={archived}
              interactive={interactive}
              hasInput={hasInput}
              canSend={canSend}
              sending={sending}
              stopCooling={stopCooling}
              sendCooling={sendCooling}
              canSteer={canSteer}
              steer={steer}
              sendKey={sendKey}
              hasKeyboard={hasKeyboard}
              onStop={stopNow}
              onSend={() => {
                void submit(steer, true);
                if (hasKeyboard) focusInput();
              }}
            />
          </div>
        </div>
      </>
    );
  },
  (prev, next) =>
    prev.onSent === next.onSent &&
    prev.start === next.start &&
    sameComposerSession(prev.session, next.session),
);
