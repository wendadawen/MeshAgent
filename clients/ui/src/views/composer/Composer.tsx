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
import { isComposing } from "../../components/keys";
import { cancelQueued, interrupt, send, sendQueuedNow, setPermission } from "../../state/actions";
import { capabilities } from "../../state/connection";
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
import { clearComposerInsert, draftOf, setDraft } from "../../state/ui";
import { clamp, useDismiss, useDragSize } from "../hooks";
import { Attachments, QueueBar, readImage, resolveImageMime } from "./ComposerParts";
import { type AgentSelection, ModelMenu } from "./ModelMenu";
import styles from "./Composer.module.css";

const MAX_IMAGES = 6;
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;

type FirstMessage = {
  choice: AgentSelection & { id: string; permission: PermissionMode };
  ready: boolean;
  onChoose: (choice: AgentSelection) => void;
  onPermission: (permission: PermissionMode) => void;
  onSend: (draft: Draft) => Promise<boolean>;
};

export function Composer(
  props: { session: Session; start?: never } | { start: FirstMessage; session?: never },
) {
  const session = props.session ?? props.start.choice;
  const sid = session.id;
  const draft = useMesh((s) => s.drafts[sid]) ?? draftOf(sid);
  const focusTick = useMesh((s) => s.focusTick);
  const composerInsert = useMesh((s) => s.composerInsert);
  const connected = useMesh((s) => s.connection.state === "connected");
  const isAdmin = useMesh((s) => s.currentLink?.level === "admin");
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
  const input = useRef<HTMLTextAreaElement>(null);
  const file = useRef<HTMLInputElement>(null);
  const modelRef = useRef<HTMLDivElement>(null);
  const closeModel = useCallback(() => setModelOpen(false), []);
  useDismiss(modelRef, modelOpen, closeModel);

  const busy = isBusy(props.session);
  const nativeSteer = useMesh(
    (s) => s.providers.find((p) => p.kind === session.provider)?.native_steer,
  );
  const steer = Boolean(nativeSteer && props.session?.status === "running");
  const primary = steer ? "插话" : busy ? "加入排队" : "发送";
  const model = models.find((m) => m.id === session.model);
  const imagesOk = model?.supports_image ?? true;
  const hasInput = draft.text.trim().length > 0 || draft.images.length > 0;
  useEffect(() => {
    if (!composerInsert || composerInsert.sessionId !== sid) return;
    const latest = draftOf(sid);
    const sep = latest.text && !/\s$/.test(latest.text) ? " " : "";
    setDraft(sid, { ...latest, text: `${latest.text}${sep}${composerInsert.text}` });
    clearComposerInsert(composerInsert.tick);
  }, [composerInsert, sid]);

  useEffect(() => {
    if (hasKeyboard && !archived) input.current?.focus({ preventScroll: true });
  }, [sid, focusTick, hasKeyboard, archived]);

  const update = (patch: Partial<typeof draft>) => setDraft(sid, { ...draft, ...patch });

  const canSend =
    !archived && connected && ready && hasInput && (imagesOk || draft.images.length === 0);
  const submit = async (inline = steer) => {
    if (!canSend || sendingRef.current) return;
    const rawText = draft.text;
    const images = draft.images;
    sendingRef.current = true;
    setSending(true);
    try {
      if (props.start) {
        await props.start.onSend(draft);
        return;
      }
      const ok = await send(sid, rawText, images, inline);
      if (ok) {
        const latest = draftOf(sid);
        if (latest.text === rawText && latest.images === images) {
          setDraft(sid, { text: "", images: [] });
        }
      }
    } finally {
      sendingRef.current = false;
      setSending(false);
    }
  };

  const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (isComposing(e)) return;
    if (e.key !== "Enter" || !hasKeyboard) return;
    const mod = e.metaKey || e.ctrlKey;
    if (!(sendKey === "mod" ? mod : !e.shiftKey && !mod)) return;
    e.preventDefault();
    if (hasInput) void submit();
  };

  const addImages = async (files: File[]) => {
    const resolved = files.map((f) => ({ file: f, info: resolveImageMime(f) }));
    const supported = resolved.filter(
      (x): x is { file: File; info: { kind: "ok"; mime: string } } =>
        x.info.kind === "ok" && Boolean(x.info.mime),
    );
    const hasUnsupported = resolved.some((x) => x.info.kind === "unsupported");
    if (hasUnsupported) {
      toast("暂不支持该图片格式（如 HEIC），请转换为 PNG/JPG/WebP/GIF", "alert");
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
    const currentCount = draftOf(sid).images.length;
    if (currentCount + valid.length > MAX_IMAGES) toast("一次最多 6 张图片", "alert");
    const read = await Promise.all(
      valid
        .slice(0, Math.max(0, MAX_IMAGES - currentCount))
        .map(({ file: f, info }) => readImage(f, info.mime)),
    );
    const added = read.filter((x): x is ImageAttachment => x !== null);
    if (added.length === 0) return;
    const latest = draftOf(sid);
    setDraft(sid, { ...latest, images: [...latest.images, ...added].slice(0, MAX_IMAGES) });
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
    const ok = await cancelQueued(sid, item.id);
    if (!ok) return;
    const latest = draftOf(sid);
    const mergedText =
      latest.text.trim().length > 0 && item.text.trim().length > 0
        ? `${item.text}\n${latest.text}`
        : item.text || latest.text;
    const mergedImages = [...item.images, ...latest.images].slice(0, MAX_IMAGES);
    setDraft(sid, { text: mergedText, images: mergedImages });
    input.current?.focus({ preventScroll: true });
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
            value={draft.text}
            placeholder={
              archived
                ? "已归档会话（取消归档后可继续对话）"
                : `发消息给 ${VENDOR_NAME[session.provider]}`
            }
            onChange={(e) => update({ text: e.target.value })}
            onKeyDown={onKeyDown}
            onPaste={onPaste}
            onFocus={() => setFocused(true)}
            onBlur={() => setFocused(false)}
          />
        </div>
        <div className={styles.ctl}>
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
            disabled={archived || (!isAdmin && session.permission === "ask")}
            className={
              session.permission === "ask" ? `${styles.chip} ${styles.chipAsk}` : styles.chip
            }
            aria-label={
              session.permission === "ask"
                ? isAdmin
                  ? "当前权限：需审批，点击切换全自动"
                  : "当前权限：需审批（仅管理员可切换全自动）"
                : "当前权限：全自动，点击切换需审批"
            }
            title={
              session.permission === "ask"
                ? isAdmin
                  ? "需审批"
                  : "需审批（仅管理员可切换全自动）"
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
          <span className={styles.spacer} />
          {busy && !archived ? (
            <button
              type="button"
              className={`${styles.send} ${styles.stop}`}
              disabled={!connected}
              aria-label="停止当前执行"
              title="停止当前执行"
              onClick={() => void interrupt(sid)}
            >
              <Icon name="stop" size={14} />
            </button>
          ) : null}
          {steer ? (
            <button
              type="button"
              title="加入排队"
              aria-label="加入排队"
              className={styles.queueSend}
              disabled={!canSend || sending}
              onClick={() => void submit(false)}
            >
              排队
            </button>
          ) : null}
          <button
            type="button"
            className={styles.send}
            disabled={!canSend || sending}
            title={primary}
            aria-label={primary}
            onClick={() => {
              void submit();
              if (hasKeyboard) input.current?.focus({ preventScroll: true });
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
    </>
  );
}
