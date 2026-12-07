// 输入舱：排队胶囊、斜杠命令、待发图片、自动增高的输入框、模型 / 权限 / 发送按钮。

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
import {
  cancelQueued,
  clear,
  compact,
  interrupt,
  send,
  sendQueuedNow,
  setPermission,
  showHelp,
  SLASH_COMMANDS,
} from "../../state/actions";
import { capabilities } from "../../state/connection";
import { modelLabel, VENDOR_NAME } from "../../state/format";
import { usePrefs } from "../../state/prefs";
import { isBusy, useModels, useQueue } from "../../state/selectors";
import { latestSideReply, openSideSession, sendToSession } from "../../state/side";
import { toast, useMesh } from "../../state/store";
import type { ImageAttachment, QueuedMessage, Session } from "../../state/types";
import { draftOf, setDraft } from "../../state/ui";
import { clamp, useDismiss, useDragSize } from "../hooks";
import { Attachments, QueueBar, readImage, SlashMenu } from "./ComposerParts";
import { ModelMenu } from "./ModelMenu";
import styles from "./Composer.module.css";

const MAX_IMAGES = 6;
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;

export function Composer(props: { session: Session }) {
  const { session } = props;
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
  const archived = session.archived;
  const [focused, setFocused] = useState(false);
  const [dropping, setDropping] = useState(false);
  const [modelOpen, setModelOpen] = useState(false);
  const [slashIndex, setSlashIndex] = useState(0);
  const [sending, setSending] = useState(false);
  const sendingRef = useRef(false);
  const input = useRef<HTMLTextAreaElement>(null);
  const file = useRef<HTMLInputElement>(null);
  const modelRef = useRef<HTMLDivElement>(null);
  const closeModel = useCallback(() => setModelOpen(false), []);
  useDismiss(modelRef, modelOpen, closeModel);

  const busy = isBusy(session);
  const model = models.find((m) => m.id === session.model);
  const imagesOk = model?.supports_image ?? true;
  const hasInput = draft.text.trim().length > 0 || draft.images.length > 0;
  const hints = /^\/\S*$/.test(draft.text)
    ? SLASH_COMMANDS.filter((c) => c.name.startsWith(draft.text))
    : [];

  const lastInsertTickRef = useRef(0);
  useEffect(() => {
    if (!composerInsert || composerInsert.sessionId !== sid) return;
    if (composerInsert.tick <= lastInsertTickRef.current) return;
    lastInsertTickRef.current = composerInsert.tick;
    const latest = draftOf(sid);
    const sep = latest.text && !/\s$/.test(latest.text) ? " " : "";
    setDraft(sid, { ...latest, text: `${latest.text}${sep}${composerInsert.text}` });
  }, [composerInsert, sid]);

  useEffect(() => {
    if (hasKeyboard && !archived) input.current?.focus({ preventScroll: true });
  }, [sid, focusTick, hasKeyboard, archived]);

  const update = (patch: Partial<typeof draft>) => setDraft(sid, { ...draft, ...patch });

  const openAndMaybeSendSide = (question: string) => {
    if (!connected || archived || session.side_of) {
      toast(
        session.side_of
          ? "旁路对话内部不支持再开旁路"
          : archived
            ? "已归档会话不支持旁路对话"
            : "当前未连接 Hub",
        "alert",
      );
      return;
    }
    void openSideSession(sid, false).then((side) => {
      if (side && question) {
        void sendToSession(side.id, question, [], false);
      }
    });
  };

  const runCommand = (raw: string): boolean => {
    const trimmed = raw.trim();
    const sideMatch = trimmed.match(/^\/(?:side|btw)(?:\s+([\s\S]+))?$/i);
    if (sideMatch) {
      openAndMaybeSendSide((sideMatch[1] ?? "").trim());
      update({ text: "" });
      return true;
    }
    if (trimmed === "/compact" || trimmed === "/clear") {
      if (!connected || archived) {
        toast(archived ? "已归档会话不支持操作，请先取消归档" : "当前未连接 Hub", "alert");
        return false;
      }
      if (trimmed === "/compact") void compact();
      else void clear();
    } else if (trimmed === "/model") setModelOpen(true);
    else if (trimmed === "/help") showHelp();
    else return false;
    update({ text: "" });
    return true;
  };

  const submit = async () => {
    if (archived || sendingRef.current) return;
    if (busy && !hasInput) {
      void interrupt();
      return;
    }
    if (!hasInput || !connected) return;
    let text = draft.text.trim();
    if (draft.images.length === 0 && runCommand(text)) return;
    if (/(^|\s)@side(\s|$)/.test(text)) {
      const sideReply = latestSideReply(sid);
      if (sideReply) {
        const quoted = sideReply
          .slice(0, 1200)
          .split(/\r?\n/)
          .map((l) => `> ${l}`)
          .join("\n");
        text = text.replace(/(^|\s)@side(\s|$)/g, `$1\n> **[旁路对话结论]**\n${quoted}\n$2`);
      } else {
        toast("当前会话还没有旁路对话回复可引用", "alert");
      }
    }
    const images = draft.images;
    sendingRef.current = true;
    setSending(true);
    try {
      const ok = await send(text, images);
      if (ok) setDraft(sid, { text: "", images: [] });
    } finally {
      sendingRef.current = false;
      setSending(false);
    }
  };

  const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (isComposing(e)) return;
    if (hints.length > 0) {
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        e.preventDefault();
        const step = e.key === "ArrowDown" ? 1 : -1;
        setSlashIndex((i) => (i + step + hints.length) % hints.length);
        return;
      }
      const picked = hints[Math.min(slashIndex, hints.length - 1)];
      if ((e.key === "Enter" || e.key === "Tab") && picked) {
        e.preventDefault();
        runCommand(picked.name);
        return;
      }
    }
    if (e.key !== "Enter" || !hasKeyboard) return;
    const mod = e.metaKey || e.ctrlKey;
    if (!(sendKey === "mod" ? mod : !e.shiftKey && !mod)) return;
    e.preventDefault();
    const head = queue[0];
    if (hasInput) void submit();
    else if (head) void sendQueuedNow(head);
  };

  const addImages = async (files: File[]) => {
    const images = files.filter((f) => f.type.startsWith("image/"));
    if (images.length === 0) return;
    if (!imagesOk) {
      toast(`${model?.label ?? session.model} 不支持图片`, "alert");
      return;
    }
    const valid = images.filter((f) => f.size <= MAX_IMAGE_BYTES);
    if (valid.length < images.length) {
      toast("单张图片不能超过 10 MB", "alert");
    }
    if (valid.length === 0) return;
    const currentCount = draftOf(sid).images.length;
    if (currentCount + valid.length > MAX_IMAGES) toast("一次最多 6 张图片", "alert");
    const read = await Promise.all(
      valid.slice(0, Math.max(0, MAX_IMAGES - currentCount)).map(readImage),
    );
    const added = read.filter((x): x is ImageAttachment => x !== null);
    if (added.length === 0) return;
    const latest = draftOf(sid);
    setDraft(sid, { ...latest, images: [...latest.images, ...added].slice(0, MAX_IMAGES) });
  };

  const onPaste = (e: ClipboardEvent) => {
    if (archived) return;
    const files = Array.from(e.clipboardData.files);
    if (files.some((f) => f.type.startsWith("image/"))) {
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
    const ok = await cancelQueued(item.id);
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

  const stopMode = busy && !hasInput;
  const boxClass = [styles.box, focused ? styles.focus : "", dropping ? styles.drop : ""]
    .filter(Boolean)
    .join(" ");
  return (
    <>
      <QueueBar
        queue={queue}
        onSendNow={(q) => void sendQueuedNow(q)}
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
        <SlashMenu
          items={hints}
          active={Math.min(slashIndex, hints.length - 1)}
          onHover={setSlashIndex}
          onPick={runCommand}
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
            onChange={(e) => {
              setSlashIndex(0);
              update({ text: e.target.value });
            }}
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
                {modelLabel(models, session.model, session.effort, session.fast, session.thinking)}
              </span>
              <Icon name="chevD" size={12} />
            </button>
            {modelOpen && !archived ? <ModelMenu session={session} busy={busy} /> : null}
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
            onClick={() => void setPermission(session.permission === "ask" ? "auto" : "ask")}
          >
            <Icon name={session.permission === "ask" ? "shield" : "bolt"} size={14} />
            <span className={styles.permLabel}>
              {session.permission === "ask" ? "需审批" : "全自动"}
            </span>
          </button>
          <span className={styles.spacer} />
          <button
            type="button"
            className={stopMode ? `${styles.send} ${styles.stop}` : styles.send}
            disabled={archived || !connected || sending || (!stopMode && !hasInput)}
            title={stopMode ? "打断" : busy ? "加入排队" : "发送"}
            onClick={() => {
              void submit();
              if (hasKeyboard) input.current?.focus({ preventScroll: true });
            }}
          >
            <Icon name={stopMode ? "stop" : "up"} size={stopMode ? 14 : 16} />
          </button>
        </div>
      </div>
    </>
  );
}
