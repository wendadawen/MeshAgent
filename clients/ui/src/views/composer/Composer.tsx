// 输入舱：排队胶囊、待发图片、自动增高的输入框、模型 / 权限 / 发送按钮。

import {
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
import { isComposing, isPostCompositionEnter } from "../../components/keys";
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
import { isBusy, useModels, useQueue } from "../../state/selectors";
import { toast, useMesh } from "../../state/store";
import type {
  Draft,
  ImageAttachment,
  PermissionMode,
  QueuedMessage,
  Session,
} from "../../state/types";
import { clearComposerInsert, draftOf, prependDraftForHub, setDraft } from "../../state/ui";
import { clamp, useDismiss, useDragSize } from "../hooks";
import { Attachments, QueueBar, readImage, resolveImageMime } from "./ComposerParts";
import { type AgentSelection, ModelMenu } from "./ModelMenu";
import styles from "./Composer.module.css";

const MAX_IMAGES = 20;
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;
const MAX_TOTAL_IMAGE_BYTES = 20 * 1024 * 1024;

function imageByteSize(img: ImageAttachment): number {
  const len = img.data_base64.length;
  if (len === 0) return 0;
  const pad = img.data_base64.endsWith("==") ? 2 : img.data_base64.endsWith("=") ? 1 : 0;
  return Math.max(0, Math.floor((len * 3) / 4) - pad);
}

type FirstMessage = {
  choice: AgentSelection & { id: string; permission: PermissionMode };
  ready: boolean;
  onChoose: (choice: AgentSelection) => void;
  onPermission: (permission: PermissionMode) => void;
  onSend: (draft: Draft) => Promise<boolean>;
};

export function Composer(
  props:
    | { session: Session; start?: never; onSent?: () => void }
    | { start: FirstMessage; session?: never; onSent?: () => void },
) {
  const session = props.session ?? props.start.choice;
  const sid = session.id;
  const draft = useMesh((s) => s.drafts[sid]) ?? draftOf(sid);
  const focusTick = useMesh((s) => s.focusTick);
  const composerInsert = useMesh((s) => s.composerInsert);
  const connected = useMesh((s) => s.connection.state === "connected");
  const hasLink = useMesh((s) => s.currentLink !== null);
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
  const lastSubmittedDraftRef = useRef<Draft | null>(null);
  const composingRef = useRef(false);
  const composingEnterAtRef = useRef<number | null>(null);
  const postCompEndAtRef = useRef<number | null>(null);
  const postCompRafRef = useRef<number | null>(null);
  const input = useRef<HTMLTextAreaElement>(null);
  const file = useRef<HTMLInputElement>(null);
  const modelRef = useRef<HTMLDivElement>(null);
  const closeModel = useCallback(() => setModelOpen(false), []);
  useDismiss(modelRef, modelOpen, closeModel);

  const clearPostCompGuard = useCallback(() => {
    postCompEndAtRef.current = null;
    if (postCompRafRef.current !== null) {
      window.cancelAnimationFrame(postCompRafRef.current);
      postCompRafRef.current = null;
    }
  }, []);

  const busy = isBusy(props.session);
  const nativeSteer = useMesh(
    (s) => s.providers.find((p) => p.kind === session.provider)?.native_steer,
  );
  const steer = Boolean(nativeSteer && props.session?.status === "running");
  const primary = steer ? "插话" : busy ? "加入排队" : "发送";
  const model = models.find((m) => m.id === session.model);
  const imagesOk = model?.supports_image ?? true;
  const hasInput = draft.text.trim().length > 0 || draft.images.length > 0;

  const focusInput = useCallback(() => {
    const el = input.current;
    if (!el || archived || document.activeElement === el) return;
    el.focus({ preventScroll: true });
    const end = el.value.length;
    el.setSelectionRange(end, end);
  }, [archived]);

  useEffect(() => {
    setModelOpen(false);
    composingRef.current = false;
    composingEnterAtRef.current = null;
    lastSubmittedDraftRef.current = null;
    clearPostCompGuard();
    return clearPostCompGuard;
  }, [sid, clearPostCompGuard]);

  useEffect(() => {
    if (!composerInsert || composerInsert.sessionId !== sid) return;
    const latest = draftOf(sid);
    const sep = latest.text && !/\s$/.test(latest.text) ? " " : "";
    setDraft(sid, { ...latest, text: `${latest.text}${sep}${composerInsert.text}` });
    clearComposerInsert(composerInsert.tick);
  }, [composerInsert, sid]);

  useEffect(() => {
    if (!hasKeyboard || archived) return;
    const state = useMesh.getState();
    if (state.dialog || state.lightbox) return;
    focusInput();
  }, [sid, focusTick, hasKeyboard, archived, focusInput]);

  const update = (patch: Partial<typeof draft>) => setDraft(sid, { ...draftOf(sid), ...patch });

  const canSend =
    !archived && connected && ready && hasInput && (imagesOk || draft.images.length === 0);
  const submit = async (inline = steer) => {
    const current = draftOf(sid);
    const liveInput = current.text.trim().length > 0 || current.images.length > 0;
    const canSubmit =
      !archived && connected && ready && liveInput && (imagesOk || current.images.length === 0);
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
    if (isComposing(e)) {
      clearPostCompGuard();
      if (e.key === "Enter") composingEnterAtRef.current = e.timeStamp;
      return;
    }
    const postCompAt = postCompEndAtRef.current;
    clearPostCompGuard();
    if (isPostCompositionEnter(e, postCompAt)) return;
    // macOS WKWebView 取消中文组词时可能漏发 compositionend，收到非组词键事件立即自愈。
    if (composingRef.current) {
      composingRef.current = false;
      if (e.currentTarget.value !== draftOf(sid).text) {
        update({ text: e.currentTarget.value });
      }
    }
    if (e.key !== "Enter" || !hasKeyboard || e.repeat) return;
    const mod = e.metaKey || e.ctrlKey;
    const wantsSend =
      sendKey === "mod" ? mod && !e.shiftKey && !e.altKey : !mod && !e.shiftKey && !e.altKey;
    if (!wantsSend) return;
    e.preventDefault();
    const current = draftOf(sid);
    if (current.text.trim().length > 0 || current.images.length > 0) void submit();
  };

  const addImages = async (files: File[]) => {
    const epoch = currentHubEpoch();
    const originHubId = useMesh.getState().hubId;
    const resolved = files.map((f) => ({ file: f, info: resolveImageMime(f) }));
    const supported = resolved.filter(
      (x): x is { file: File; info: { kind: "ok"; mime: string } } =>
        x.info.kind === "ok" && Boolean(x.info.mime),
    );
    const hasUnsupported = resolved.some((x) => x.info.kind === "unsupported");
    if (hasUnsupported) {
      toast("暂不支持该图片格式，仅支持 PNG/JPG/WebP/GIF", "alert");
    }
    if (supported.length === 0) return;
    if (!imagesOk) {
      toast(`${model?.label ?? session.model} 不支持图片`, "alert");
      return;
    }
    const valid = supported.filter((x) => x.file.size <= MAX_IMAGE_BYTES);
    if (valid.length < supported.length) {
      toast("单张图片不能超过 10 MB", "alert");
    }
    if (valid.length === 0) return;
    const existingImages = draftOf(sid).images;
    const currentCount = existingImages.length;
    if (currentCount + valid.length > MAX_IMAGES) {
      toast(`一次最多 ${MAX_IMAGES} 张图片`, "alert");
    }
    const withinCount = valid.slice(0, Math.max(0, MAX_IMAGES - currentCount));
    let usedBytes = existingImages.reduce((sum, img) => sum + imageByteSize(img), 0);
    const accepted: typeof withinCount = [];
    let totalExceeded = false;
    for (const item of withinCount) {
      if (usedBytes + item.file.size > MAX_TOTAL_IMAGE_BYTES) {
        totalExceeded = true;
        continue;
      }
      usedBytes += item.file.size;
      accepted.push(item);
    }
    if (totalExceeded) {
      toast("图片总大小不能超过 20 MB", "alert");
    }
    if (accepted.length === 0) return;
    const read = await Promise.all(accepted.map(({ file: f, info }) => readImage(f, info.mime)));
    const added = read.filter((x): x is ImageAttachment => x !== null);
    if (added.length === 0 || !isHubEpoch(epoch) || useMesh.getState().hubId !== originHubId)
      return;
    const latest = draftOf(sid);
    let latestBytes = latest.images.reduce((sum, img) => sum + imageByteSize(img), 0);
    const merged = [...latest.images];
    let latestOverflow = false;
    for (const img of added) {
      if (merged.length >= MAX_IMAGES) break;
      const size = imageByteSize(img);
      if (latestBytes + size > MAX_TOTAL_IMAGE_BYTES) {
        latestOverflow = true;
        continue;
      }
      latestBytes += size;
      merged.push(img);
    }
    if (latestOverflow && !totalExceeded) {
      toast("图片总大小不能超过 20 MB", "alert");
    }
    setDraft(sid, { ...latest, images: merged });
  };

  const onPaste = (e: ClipboardEvent) => {
    if (archived) return;
    const files = Array.from(e.clipboardData.files);
    if (files.some((f) => resolveImageMime(f).kind !== "ignore")) {
      e.preventDefault();
      void addImages(files);
    }
  };
  const onDrop = (e: DragEvent) => {
    e.preventDefault();
    setDropping(false);
    if (archived) return;
    void addImages(Array.from(e.dataTransfer.files));
  };
  const dragHeight = useDragSize({
    axis: "y",
    sign: -1,
    get: () => input.current?.offsetHeight ?? 0,
    apply: (h) => setPrefs({ inputMin: clamp(h, 0, Math.round(window.innerHeight * 0.6)) }),
  });

  const recallQueued = async (item: QueuedMessage) => {
    const epoch = currentHubEpoch();
    const targetHubId = useMesh.getState().hubId;
    const gen = currentHubGen(targetHubId);
    const ok = await cancelQueued(sid, item.id);
    if (!ok || !isHubGen(targetHubId, gen)) return;
    prependDraftForHub(targetHubId, sid, { text: item.text, images: item.images }, MAX_IMAGES);
    if (isHubEpoch(epoch)) input.current?.focus({ preventScroll: true });
  };

  const boxClass = [styles.box, focused ? styles.focus : "", dropping ? styles.drop : ""]
    .filter(Boolean)
    .join(" ");
  return (
    <>
      <QueueBar
        queue={queue}
        onSendNow={busy || !connected ? undefined : (q) => void sendQueuedNow(sid, q)}
        onRemove={(item) => void recallQueued(item)}
      />
      <div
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
        <Attachments
          images={draft.images}
          onRemove={(i) => update({ images: draft.images.filter((_, j) => j !== i) })}
        />
        <div className={styles.grow} data-value={draft.text}>
          <textarea
            ref={input}
            rows={1}
            disabled={archived}
            enterKeyHint={hasKeyboard && sendKey === "enter" ? "send" : "enter"}
            value={draft.text}
            placeholder={
              archived ? "已归档，恢复后可继续" : `发消息给 ${VENDOR_NAME[session.provider]}`
            }
            onChange={(e) => update({ text: e.target.value })}
            onCompositionStart={() => {
              composingRef.current = true;
              composingEnterAtRef.current = null;
              clearPostCompGuard();
            }}
            onCompositionEnd={(e) => {
              composingRef.current = false;
              const enterAt = composingEnterAtRef.current;
              composingEnterAtRef.current = null;
              const enterHandledBeforeEnd =
                enterAt !== null && e.timeStamp - enterAt >= 0 && e.timeStamp - enterAt <= 80;
              if (!enterHandledBeforeEnd) {
                clearPostCompGuard();
                postCompEndAtRef.current = e.timeStamp;
                postCompRafRef.current = window.requestAnimationFrame(() => {
                  postCompEndAtRef.current = null;
                  postCompRafRef.current = null;
                });
              }
              if (e.currentTarget.value !== draftOf(sid).text) {
                update({ text: e.currentTarget.value });
              }
            }}
            onKeyDown={onKeyDown}
            onPaste={onPaste}
            onFocus={() => setFocused(true)}
            onBlur={(e) => {
              setFocused(false);
              if (composingRef.current) {
                composingRef.current = false;
                if (e.currentTarget.value !== draftOf(sid).text) {
                  update({ text: e.currentTarget.value });
                }
              }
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
                void addImages(Array.from(e.target.files ?? []));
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
              disabled={archived || (!hasLink && session.permission === "ask")}
              className={
                session.permission === "ask"
                  ? `${styles.chip} ${styles.perm} ${styles.chipAsk}`
                  : `${styles.chip} ${styles.perm}`
              }
              aria-label={
                session.permission === "ask"
                  ? hasLink
                    ? "当前权限：需审批，点击切换全自动"
                    : "当前权限：需审批（等待确认当前 Link 身份）"
                  : "当前权限：全自动，点击切换需审批"
              }
              title={
                session.permission === "ask"
                  ? hasLink
                    ? "需审批"
                    : "需审批（等待确认当前 Link 身份）"
                  : "全自动"
              }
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
            {busy && !archived ? (
              <button
                type="button"
                className={styles.stop}
                disabled={!connected}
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
                <span className={styles.actionName}>停止</span>
              </button>
            ) : null}
            {steer ? (
              <button
                type="button"
                title="加入排队"
                aria-label="加入排队"
                className={styles.queueSend}
                disabled={!canSend || sending}
                onClick={() => {
                  void submit(false);
                  if (hasKeyboard) focusInput();
                }}
              >
                排队
              </button>
            ) : null}
            <button
              type="button"
              className={busy ? `${styles.send} ${styles.sendText}` : styles.send}
              disabled={!canSend || sending}
              title={primary}
              aria-label={primary}
              onClick={() => {
                void submit();
                if (hasKeyboard) focusInput();
              }}
            >
              {busy ? (
                <span className={styles.actionName}>{steer ? "插话" : "排队"}</span>
              ) : (
                <Icon name="up" size={16} />
              )}
            </button>
          </div>
        </div>
      </div>
    </>
  );
}
