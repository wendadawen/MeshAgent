// 悬浮一体化输入舱：自适应增高、图片粘贴/拖拽、模型/推理强度/快速档弹层、权限切换与排队/插话/打断。

import { useEffect, useRef, useState, type ClipboardEvent, type DragEvent, type KeyboardEvent } from "react";
import { Icon } from "../components/Icon";
import { EFFORT_LABELS, ModelPopover } from "../components/ModelPopover";
import { readFileBase64 } from "../state/prefs";
import type { ImageAttachment, ProviderInfo, QueuedMessage, Session, SessionDraft, SlashCommand } from "../state/types";
import styles from "./ComposerBar.module.css";

export function ComposerBar(props: {
  session: Session;
  providerInfo: ProviderInfo | null;
  draft: SessionDraft;
  onDraftChange: (next: SessionDraft) => void;
  queue: QueuedMessage[];
  slash: SlashCommand[];
  busy: boolean;
  onSend: (text: string, images: ImageAttachment[], steer: boolean) => void;
  onCancel: (queueId: string) => void;
  onInterrupt: () => void;
  onModelChange: (model: string, effort: string | null, fast: boolean) => void;
  onPermissionChange: (permission: "auto" | "ask") => void;
}) {
  const { session, draft } = props;
  const [focused, setFocused] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [modelOpen, setModelOpen] = useState(false);
  const [slashIndex, setSlashIndex] = useState(0);
  const textRef = useRef<HTMLTextAreaElement>(null);
  const fileRef = useRef<HTMLInputElement>(null);
  const popRef = useRef<HTMLDivElement>(null);

  const models = props.providerInfo?.models ?? [];
  const activeModelInfo = models.find((m) => m.id === session.model) ?? null;
  const supportsImage = activeModelInfo ? activeModelInfo.supports_image : true;

  const keyword =
    draft.text.startsWith("/") && !draft.text.includes("\n")
      ? (draft.text.slice(1).split(/\s/)[0] ?? "")
      : null;
  const hints =
    keyword === null
      ? []
      : props.slash.filter((item) => item.name.replace(/^\//, "").toLowerCase().includes(keyword.toLowerCase()));

  useEffect(() => {
    setSlashIndex(0);
  }, [keyword]);

  useEffect(() => {
    const el = textRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${Math.min(184, Math.max(40, el.scrollHeight))}px`;
  }, [draft.text]);

  useEffect(() => {
    if (!modelOpen) return;
    const onDown = (event: MouseEvent) => {
      if (popRef.current && !popRef.current.contains(event.target as Node)) setModelOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [modelOpen]);

  const setText = (text: string) => props.onDraftChange({ ...draft, text });

  const appendFiles = async (files: FileList | File[]) => {
    if (!supportsImage) return;
    const next: ImageAttachment[] = [...draft.images];
    for (const file of Array.from(files)) {
      if (!file.type.startsWith("image/") || next.length >= 6) continue;
      const b64 = await readFileBase64(file);
      if (b64) next.push({ name: file.name || "image.png", mime_type: file.type, data_base64: b64 });
    }
    props.onDraftChange({ ...draft, images: next });
  };

  const submit = (steer: boolean) => {
    const text = draft.text.trim();
    if (!text && draft.images.length === 0) return;
    const images = draft.images;
    props.onDraftChange({ text: "", images: [] });
    props.onSend(text, images, steer);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (hints.length > 0) {
      if (event.key === "ArrowDown") { event.preventDefault(); setSlashIndex((i) => (i + 1) % hints.length); return; }
      if (event.key === "ArrowUp") { event.preventDefault(); setSlashIndex((i) => (i - 1 + hints.length) % hints.length); return; }
      if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
        const picked = hints[slashIndex];
        if (picked) { event.preventDefault(); setText(`${picked.name.startsWith("/") ? picked.name : `/${picked.name}`} `); return; }
      }
    }
    if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) { event.preventDefault(); submit(false); }
  };

  const onPaste = (event: ClipboardEvent<HTMLTextAreaElement>) => {
    const files = Array.from(event.clipboardData.items)
      .filter((item) => item.kind === "file" && item.type.startsWith("image/"))
      .map((item) => item.getAsFile())
      .filter((file): file is File => file !== null);
    if (files.length > 0) {
      event.preventDefault();
      void appendFiles(files);
    }
  };

  const onDrop = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    setDragging(false);
    if (event.dataTransfer.files.length > 0) void appendFiles(event.dataTransfer.files);
  };

  const canSend = draft.text.trim().length > 0 || draft.images.length > 0;
  const composerClass = [styles.composer, focused ? styles.focus : "", dragging ? styles.drop : ""]
    .filter(Boolean)
    .join(" ");

  return (
    <div className={styles.dock}>
      <div className={styles.dockIn}>
        {props.queue.length > 0 ? (
          <div className={styles.queue}>
            {props.queue.map((item) => (
              <div key={item.id} className={styles.qChip}>
                <Icon name="queue" size={13} className={styles.mutedIco} />
                <span className={styles.qText} title={item.text}>
                  {item.text}
                </span>
                <button type="button" className={styles.qCancel} onClick={() => props.onCancel(item.id)}>
                  <Icon name="x" size={12} />
                </button>
              </div>
            ))}
          </div>
        ) : null}

        <div
          className={composerClass}
          onDragOver={(e) => { e.preventDefault(); setDragging(true); }}
          onDragLeave={() => setDragging(false)}
          onDrop={onDrop}
        >
          {hints.length > 0 ? (
            <div className={styles.slash}>
              {hints.map((item, idx) => {
                const label = item.name.startsWith("/") ? item.name : `/${item.name}`;
                return (
                  <button
                    key={item.name}
                    type="button"
                    className={idx === slashIndex ? `${styles.sl} ${styles.slOn}` : styles.sl}
                    onMouseEnter={() => setSlashIndex(idx)}
                    onClick={() => setText(`${label} `)}
                  >
                    <span className={styles.mono}>{label}</span>
                    <span className={styles.slDesc}>{item.description}</span>
                  </button>
                );
              })}
            </div>
          ) : null}

          {draft.images.length > 0 ? (
            <div className={styles.atts}>
              {draft.images.map((img, i) => (
                <div key={`${img.name}-${i}`} className={styles.att}>
                  <img className={styles.attImg} src={`data:${img.mime_type};base64,${img.data_base64}`} alt={img.name} />
                  <span className={styles.attName}>{img.name}</span>
                  <button
                    type="button"
                    className={styles.attDel}
                    aria-label="移除图片"
                    onClick={() =>
                      props.onDraftChange({ ...draft, images: draft.images.filter((_, idx) => idx !== i) })
                    }
                  >
                    <Icon name="x" size={10} />
                  </button>
                </div>
              ))}
            </div>
          ) : null}

          <textarea
            ref={textRef}
            className={styles.input}
            rows={1}
            value={draft.text}
            placeholder={props.busy ? "运行中，输入可排队或插话…" : "发消息，/ 查看命令，支持粘贴图片…"}
            onFocus={() => setFocused(true)}
            onBlur={() => setFocused(false)}
            onChange={(event) => setText(event.target.value)}
            onKeyDown={onKeyDown}
            onPaste={onPaste}
          />

          <div className={styles.ctl} ref={popRef}>
            <button
              type="button"
              className={styles.ib}
              disabled={!supportsImage}
              title={supportsImage ? "添加图片" : "当前模型不支持图片输入"}
              onClick={() => fileRef.current?.click()}
            >
              <Icon name="image" size={15} />
            </button>
            <input
              ref={fileRef}
              type="file"
              accept="image/*"
              multiple
              className={styles.hiddenFile}
              onChange={(e) => {
                if (e.target.files) void appendFiles(e.target.files);
                e.target.value = "";
              }}
            />

            <button
              type="button"
              className={modelOpen ? `${styles.chip} ${styles.chipOn}` : styles.chip}
              onClick={() => setModelOpen((v) => !v)}
            >
              <span className={styles.chipModel}>{activeModelInfo?.label ?? session.model}</span>
              {session.effort ? (
                <span className={styles.chipMeta}>{EFFORT_LABELS[session.effort] ?? session.effort}</span>
              ) : null}
              {session.fast ? <Icon name="bolt" size={12} className={styles.accentIco} /> : null}
              <Icon name="updown" size={12} />
            </button>

            <button
              type="button"
              className={session.permission === "ask" ? `${styles.chip} ${styles.chipAsk}` : styles.chip}
              title="切换工具执行权限"
              onClick={() => props.onPermissionChange(session.permission === "auto" ? "ask" : "auto")}
            >
              <Icon name={session.permission === "ask" ? "shield" : "bolt"} size={13} />
              <span>{session.permission === "ask" ? "需审批" : "全自动"}</span>
            </button>

            <span className={styles.spacer} />

            {props.busy ? (
              <div className={styles.busyActs}>
                {canSend ? (
                  <>
                    <button type="button" className={styles.queueBtn} onClick={() => submit(false)}>排队</button>
                    <button type="button" className={styles.steerBtn} onClick={() => submit(true)}>插话</button>
                  </>
                ) : null}
                <button type="button" className={styles.stopBtn} title="打断当前轮次" onClick={props.onInterrupt}>
                  <Icon name="stop" size={14} />
                </button>
              </div>
            ) : (
              <button
                type="button"
                className={styles.sendBtn}
                disabled={!canSend}
                title="发送 (Enter)"
                onClick={() => submit(false)}
              >
                <Icon name="up" size={16} />
              </button>
            )}

            {modelOpen ? (
              <ModelPopover
                provider={session.provider}
                models={models}
                currentModel={session.model}
                currentEffort={session.effort}
                currentFast={session.fast}
                onChange={props.onModelChange}
              />
            ) : null}
          </div>
        </div>
      </div>
    </div>
  );
}
