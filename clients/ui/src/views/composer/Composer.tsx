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
import { cancelQueued, interrupt, send, sendQueuedNow, setPermission } from "../../state/actions";
import {
  capabilities,
  currentHubEpoch,
  currentHubGen,
  isHubEpoch,
  isHubGen,
} from "../../state/connection";
import { modelLabel, VENDOR_NAME } from "../../state/format";
import { usePrefs } from "../../state/prefs";
import { isInteractive } from "../../state/reconnectGrace";
import { isBusy, useModels, useQueue } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Draft, PermissionMode, QueuedMessage, Session } from "../../state/types";
import { clearComposerInsert, draftOf, prependDraftForHub, setDraft } from "../../state/ui";
import { clamp, useDismiss, useDragSize } from "../hooks";
import { Attachments, QueueBar, resolveImageMime } from "./ComposerParts";
import { addComposerImages, MAX_IMAGES } from "./composerImages";
import { type AgentSelection, ModelMenu } from "./ModelMenu";
import { useComposerDraft } from "./useComposerDraft";
import styles from "./Composer.module.css";

type FirstMessage = {
  choice: AgentSelection & { id: string; permission: PermissionMode };
  ready: boolean;
  onChoose: (choice: AgentSelection) => void;
  onPermission: (permission: PermissionMode) => void;
  onSend: (draft: Draft) => Promise<boolean>;
};

function sameComposerSession(a: Session | undefined, b: Session | undefined): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return (
    a.id === b.id &&
    a.provider === b.provider &&
    a.model === b.model &&
    a.effort === b.effort &&
    a.fast === b.fast &&
    a.thinking === b.thinking &&
    a.context_tier === b.context_tier &&
    a.permission === b.permission &&
    a.status === b.status &&
    a.archived === b.archived
  );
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
    const focusTick = useMesh((s) => s.focusTick);
    const composerInsert = useMesh((s) => s.composerInsert);
    const interactive = useMesh(isInteractive);
    const queue = useQueue(sid);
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
    const sendingRef = useRef(false);
    const recallingIdsRef = useRef<Set<string>>(new Set());
    const lastSubmittedDraftRef = useRef<Draft | null>(null);
    const dragRafRef = useRef<number | null>(null);
    const dragPendingRef = useRef(0);
    const boxRef = useRef<HTMLDivElement>(null);
    const activeScopeRef = useRef({ sid, hubId });
    activeScopeRef.current = { sid, hubId };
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
    const nativeSteer = useMesh(
      (s) => s.providers.find((p) => p.kind === session.provider)?.native_steer,
    );
    const steer = Boolean(nativeSteer && props.session?.status === "running");
    const primary = steer ? "插话" : busy ? "加入排队" : "发送";
    const model = models.find((m) => m.id === session.model);
    const imagesOk = model?.supports_image ?? true;
    const hasInput = hasText || draftImages.length > 0;

    const focusInput = useCallback(() => {
      const el = input.current;
      if (!el || archived || document.activeElement === el) return;
      el.focus({ preventScroll: true });
      const end = el.value.length;
      el.setSelectionRange(end, end);
    }, [archived]);

    useEffect(() => {
      setModelOpen(false);
      lastSubmittedDraftRef.current = null;
      recallingIdsRef.current.clear();
      ime.reset();
      return ime.reset;
    }, [sid, ime.reset]);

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
      focusInput();
    }, [sid, focusTick, hasKeyboard, archived, focusInput]);

    const syncDraftFromDom = (value: string, forceFlush = false) => {
      if (value !== textRef.current) {
        commitLocalText(value, forceFlush);
      } else if (forceFlush) {
        flushText(sid, value, hubId);
      }
    };

    const canSend =
      !archived && interactive && ready && hasInput && (imagesOk || draftImages.length === 0);
    const submit = async (inline = steer) => {
      flushText(sid, input.current?.value ?? textRef.current, hubId);
      const current = draftOf(sid);
      const liveInput = current.text.trim().length > 0 || current.images.length > 0;
      const canSubmit =
        !archived && interactive && ready && liveInput && (imagesOk || current.images.length === 0);
      if (!canSubmit) return;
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
      // 仅拦同条草稿的重复连击；乐观清空后立即释放输入提交，允许连续输入下一句。
      if (lastSubmittedDraftRef.current === current) return;
      lastSubmittedDraftRef.current = current;
      const pending = send(sid, current.text, current.images, inline, current);
      props.onSent?.();
      try {
        await pending;
      } finally {
        if (lastSubmittedDraftRef.current === current) lastSubmittedDraftRef.current = null;
      }
    };

    const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
      if (e.defaultPrevented) return;
      if (ime.shouldIgnoreKeyDown(e)) return;
      // macOS WKWebView 取消中文组词时可能漏发 compositionend，收到非组词键事件立即自愈。
      syncDraftFromDom(e.currentTarget.value);
      if (e.key !== "Enter" || !hasKeyboard || e.repeat) return;
      const mod = e.metaKey || e.ctrlKey;
      const wantsSend =
        sendKey === "mod" ? mod && !e.shiftKey && !e.altKey : !mod && !e.shiftKey && !e.altKey;
      if (!wantsSend) return;
      e.preventDefault();
      flushText(sid, e.currentTarget.value, hubId);
      const current = draftOf(sid);
      if (current.text.trim().length > 0 || current.images.length > 0) {
        void submit();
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
        modelName: model?.label ?? session.model,
      });
    };

    const onPaste = (e: ClipboardEvent) => {
      if (archived) return;
      const files = Array.from(e.clipboardData.files);
      if (files.some((f) => resolveImageMime(f).kind !== "ignore")) {
        e.preventDefault();
        addImages(files);
      }
    };
    const onDrop = (e: DragEvent) => {
      e.preventDefault();
      setDropping(false);
      if (archived) return;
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

    const sendQueuedItem = useCallback(
      (item: QueuedMessage) => {
        void sendQueuedNow(sid, item);
      },
      [sid],
    );

    const recallQueued = useCallback(
      async (item: QueuedMessage) => {
        if (recallingIdsRef.current.has(item.id)) return;
        recallingIdsRef.current.add(item.id);
        const epoch = currentHubEpoch();
        const targetHubId = useMesh.getState().hubId;
        const gen = currentHubGen(targetHubId);
        try {
          const recalled = await cancelQueued(sid, item.id);
          if (!recalled || !isHubGen(targetHubId, gen)) return;
          const source = recalled === true ? item : recalled;
          const images = source.images.filter((img) => img.data_base64.trim().length > 0);
          // 异步撤回完成时若仍停留在同一会话与 Hub，先刷出本地未落库文字防并发丢失。
          if (activeScopeRef.current.sid === sid && activeScopeRef.current.hubId === targetHubId) {
            flushText(sid, input.current?.value ?? textRef.current, targetHubId);
          }
          prependDraftForHub(targetHubId, sid, { text: source.text, images }, MAX_IMAGES);
          if (isHubEpoch(epoch)) input.current?.focus({ preventScroll: true });
        } finally {
          recallingIdsRef.current.delete(item.id);
        }
      },
      [sid, flushText],
    );

    const onQueueRemove = useCallback(
      (item: QueuedMessage) => {
        void recallQueued(item);
      },
      [recallQueued],
    );

    const boxClass = [styles.box, focused ? styles.focus : "", dropping ? styles.drop : ""]
      .filter(Boolean)
      .join(" ");
    const permDisabled = archived || (!props.start && !interactive);
    return (
      <>
        <QueueBar
          queue={queue}
          onSendNow={!archived && interactive ? sendQueuedItem : undefined}
          onRemove={onQueueRemove}
        />
        <div
          ref={boxRef}
          className={boxClass}
          onDragOver={(e) => {
            if (e.dataTransfer.types.includes("Files")) {
              e.preventDefault();
              setDropping(true);
            }
          }}
          onDragLeave={(e) => {
            if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDropping(false);
          }}
          onDrop={onDrop}
        >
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
              onChange={(e) => commitLocalText(e.target.value)}
              onCompositionStart={ime.onCompositionStart}
              onCompositionEnd={(e) => {
                ime.onCompositionEnd(e);
                syncDraftFromDom(e.currentTarget.value, true);
              }}
              onKeyDown={onKeyDown}
              onPaste={onPaste}
              onFocus={() => setFocused(true)}
              onBlur={(e) => {
                setFocused(false);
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
                      : `${model?.label ?? session.model} 不支持图片`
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
                      session.model,
                      session.effort,
                      session.fast,
                      session.thinking,
                      session.context_tier,
                    )}
                  </span>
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
            <div className={styles.actions}>
              {busy && !archived && !hasInput ? (
                <button
                  type="button"
                  className={styles.stop}
                  disabled={!interactive}
                  aria-label="停止当前执行"
                  title="停止当前执行"
                  onMouseDown={(e) => {
                    if (hasKeyboard) e.preventDefault();
                  }}
                  onClick={() => {
                    void interrupt(sid);
                    if (hasKeyboard) focusInput();
                  }}
                >
                  <Icon name="stop" size={12} />
                </button>
              ) : (
                <button
                  type="button"
                  className={styles.send}
                  disabled={!canSend || sending}
                  title={primary}
                  aria-label={primary}
                  onMouseDown={(e) => {
                    if (hasKeyboard) e.preventDefault();
                  }}
                  onClick={() => {
                    void submit();
                    if (hasKeyboard) focusInput();
                  }}
                >
                  <Icon name="up" size={16} />
                </button>
              )}
            </div>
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
