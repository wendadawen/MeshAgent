// 悬浮一体化输入舱（1:1 对齐 docs/prototype/meshagent.html：单主按钮、队内插话、顶沿拖动条与模型弹层）。

import { useEffect, useRef, useState, type ClipboardEvent, type DragEvent, type KeyboardEvent } from "react";
import { Icon, VENDOR_LABELS, VendorBadge } from "../components/Icon";
import { ModelPopover, formatModelBadge } from "../components/ModelPopover";
import { lsGet, lsSet, readFileBase64, type SendKeyPref } from "../state/prefs";
import type { ImageAttachment, ProviderInfo, QueuedMessage, Session, SessionDraft, SlashCommand } from "../state/types";
import styles from "./ComposerBar.module.css";

export function ComposerBar(props: {
  session: Session;
  providerInfo: ProviderInfo | null;
  sendKey: SendKeyPref;
  draft: SessionDraft;
  onDraftChange: (next: SessionDraft) => void;
  queue: QueuedMessage[];
  slash: SlashCommand[];
  busy: boolean;
  onSend: (text: string, images: ImageAttachment[], steer: boolean) => void;
  onCancel: (queueId: string) => void;
  onSteerQueued: (item: QueuedMessage) => void;
  onInterrupt: () => void;
  onModelChange: (model: string, effort: string | null, fast: boolean) => void;
  onPermissionChange: (permission: "auto" | "ask") => void;
}) {
  const { session, draft } = props;
  const [focused, setFocused] = useState(false);
  const [draggingFile, setDraggingFile] = useState(false);
  const [modelOpen, setModelOpen] = useState(false);
  const [slashIndex, setSlashIndex] = useState(0);
  const [minH, setMinH] = useState<number>(() => Number(lsGet("meshagent.inMin")) || 0);
  const textRef = useRef<HTMLTextAreaElement>(null);
  const fileRef = useRef<HTMLInputElement>(null);
  const popRef = useRef<HTMLDivElement>(null);

  const models = props.providerInfo?.models ?? [];
  const activeModel = models.find((m) => m.id === session.model) ?? null;
  const supportsImage = activeModel ? activeModel.supports_image : true;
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
    const base = Math.max(40, minH);
    const max = Math.max(200, base);
    el.style.height = `${Math.max(base, Math.min(el.scrollHeight, max))}px`;
    el.style.overflowY = el.scrollHeight > max ? "auto" : "hidden";
  }, [draft.text, minH]);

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
      if (b64) next.push({ name: file.name || "粘贴的图片.png", mime_type: file.type, data_base64: b64 });
    }
    props.onDraftChange({ ...draft, images: next });
  };

  const hasInput = draft.text.trim().length > 0 || draft.images.length > 0;

  const submit = () => {
    if (props.busy && !hasInput) { props.onInterrupt(); return; }
    if (!hasInput) return;
    const text = draft.text.trim();
    const images = draft.images;
    props.onDraftChange({ text: "", images: [] });
    props.onSend(text, images, false);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (hints.length > 0) {
      if (event.key === "ArrowDown") { event.preventDefault(); setSlashIndex((i) => (i + 1) % hints.length); return; }
      if (event.key === "ArrowUp") { event.preventDefault(); setSlashIndex((i) => (i - 1 + hints.length) % hints.length); return; }
      if ((event.key === "Enter" || event.key === "Tab") && !event.shiftKey && !event.nativeEvent.isComposing) {
        const picked = hints[slashIndex];
        if (picked) { event.preventDefault(); setText(`${picked.name.startsWith("/") ? picked.name : `/${picked.name}`} `); return; }
      }
    }
    if (event.key !== "Enter" || event.nativeEvent.isComposing) return;
    const mod = event.metaKey || event.ctrlKey;
    if ((props.sendKey === "mod" ? mod : !event.shiftKey && !mod) && hasInput) { event.preventDefault(); submit(); }
  };

  const startHeightDrag = (startY: number) => {
    const startH = textRef.current?.offsetHeight ?? 44;
    let latest = startH;
    const onMove = (ev: MouseEvent) => { latest = Math.max(0, Math.min(Math.round(window.innerHeight * 0.5), startH + startY - ev.clientY)); setMinH(latest); };
    const onUp = () => { document.removeEventListener("mousemove", onMove); document.removeEventListener("mouseup", onUp); lsSet("meshagent.inMin", String(latest)); };
    document.addEventListener("mousemove", onMove);
    document.addEventListener("mouseup", onUp);
  };

  const onPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const files = Array.from(e.clipboardData.items).map((i) => (i.kind === "file" && i.type.startsWith("image/") ? i.getAsFile() : null)).filter((f): f is File => f !== null);
    if (files.length > 0) { e.preventDefault(); void appendFiles(files); }
  };
  const onDrop = (e: DragEvent<HTMLDivElement>) => {
    e.preventDefault(); setDraggingFile(false);
    if (e.dataTransfer.files.length > 0) void appendFiles(e.dataTransfer.files);
  };
  const stopMode = props.busy && !hasInput;
  const composerClass = [styles.composer, focused ? styles.focus : "", draggingFile ? styles.drop : ""]
    .filter(Boolean)
    .join(" ");

  return (
    <div className={styles.dock}>
      <div className={styles.dockIn}>
        {props.queue.length > 0 ? (
          <div className={styles.queue}>
            {props.queue.map((item) => (
              <div key={item.id} className={styles.qChip}>
                <Icon name="queue" size={14} className={styles.mutedIco} />
                <span className={styles.qText} title={item.text}>
                  {item.text}
                </span>
                <button
                  type="button"
                  className={styles.qAct}
                  title="立即发送（插话）"
                  onClick={() => props.onSteerQueued(item)}
                >
                  <Icon name="steer" size={14} />
                </button>
                <button type="button" className={styles.qAct} title="移除" onClick={() => props.onCancel(item.id)}>
                  <Icon name="x" size={13} />
                </button>
              </div>
            ))}
          </div>
        ) : null}

        <div
          className={composerClass}
          onDragOver={(e) => { e.preventDefault(); setDraggingFile(true); }}
          onDragLeave={() => setDraggingFile(false)}
          onDrop={onDrop}
        >
          <div
            className={styles.cgrip}
            title="拖动调整输入框高度，双击还原"
            onMouseDown={(e) => { if (e.button === 0) startHeightDrag(e.clientY); }}
            onDoubleClick={() => { setMinH(0); lsSet("meshagent.inMin", "0"); }}
          />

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
                    aria-label="移除"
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
            placeholder={`发消息给 ${VENDOR_LABELS[session.provider]}`}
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
              title={supportsImage ? "添加图片" : `${activeModel?.label ?? session.model} 不支持图片`}
              onClick={() => fileRef.current?.click()}
            >
              <Icon name="image" size={16} />
            </button>
            <input
              ref={fileRef}
              type="file"
              accept="image/*"
              multiple
              className={styles.hiddenFile}
              onChange={(e) => { if (e.target.files) void appendFiles(e.target.files); e.target.value = ""; }}
            />

            <button
              type="button"
              className={modelOpen ? `${styles.chip} ${styles.chipOn}` : styles.chip}
              onClick={() => setModelOpen((v) => !v)}
            >
              <VendorBadge kind={session.provider} size="xs" />
              <span className={styles.chipModel}>
                {formatModelBadge(activeModel?.label ?? session.model, session.effort, session.fast)}
              </span>
              <Icon name="chevD" size={12} />
            </button>

            <button
              type="button"
              className={session.permission === "ask" ? `${styles.chip} ${styles.chipAsk}` : styles.chip}
              title={session.permission === "ask" ? "需审批" : "全自动"}
              onClick={() => props.onPermissionChange(session.permission === "auto" ? "ask" : "auto")}
            >
              <Icon name={session.permission === "ask" ? "shield" : "bolt"} size={14} />
              <span className={styles.permLb}>{session.permission === "ask" ? "需审批" : "全自动"}</span>
            </button>

            <span className={styles.spacer} />

            <button
              type="button"
              className={stopMode ? `${styles.sendBtn} ${styles.stopBtn}` : styles.sendBtn}
              disabled={!stopMode && !hasInput}
              title={stopMode ? "打断" : props.busy ? "加入排队" : "发送"}
              onClick={submit}
            >
              <Icon name={stopMode ? "stop" : "up"} size={stopMode ? 14 : 16} />
            </button>

            {modelOpen ? (
              <ModelPopover
                provider={session.provider}
                models={models}
                currentModel={session.model}
                currentEffort={session.effort}
                currentFast={session.fast}
                busy={props.busy}
                onChange={props.onModelChange}
              />
            ) : null}
          </div>
        </div>
      </div>
    </div>
  );
}
