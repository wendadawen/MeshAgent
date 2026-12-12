// 输入舱的附属部分：排队胶囊、待发图片。

import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import type { ImageAttachment, QueuedMessage } from "../../state/types";
import styles from "./Composer.module.css";

export function QueueBar(props: {
  queue: QueuedMessage[];
  onSendNow?: (item: QueuedMessage) => void;
  onRemove: (item: QueuedMessage) => void;
}) {
  if (props.queue.length === 0) return null;
  return (
    <div className={styles.queue}>
      {props.queue.map((item) => (
        <div key={item.id} className={styles.qchip}>
          <Icon name="queue" size={14} className={styles.qIco} />
          <span className={styles.qText} title={item.text}>
            {item.text || item.images[0]?.name}
          </span>
          {props.onSendNow ? (
            <IconButton size="row" title="立即发送" onClick={() => props.onSendNow?.(item)}>
              <Icon name="inter" size={14} />
            </IconButton>
          ) : null}
          <IconButton size="row" title="撤回并编辑" onClick={() => props.onRemove(item)}>
            <Icon name="x" size={13} />
          </IconButton>
        </div>
      ))}
    </div>
  );
}

export function Attachments(props: {
  images: ImageAttachment[];
  onRemove: (index: number) => void;
}) {
  if (props.images.length === 0) return null;
  return (
    <div className={styles.atts}>
      {props.images.map((img, i) => (
        <div key={`${img.name}${i}`} className={styles.att}>
          <img
            className={styles.attThumb}
            src={`data:${img.mime_type};base64,${img.data_base64}`}
            alt=""
          />
          <span className={styles.attName}>{img.name}</span>
          <button
            type="button"
            className={styles.attRemove}
            aria-label="移除"
            onClick={() => props.onRemove(i)}
          >
            <Icon name="x" size={10} />
          </button>
        </div>
      ))}
    </div>
  );
}

const EXT_IMAGE_MIME: Record<string, string> = {
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  webp: "image/webp",
  gif: "image/gif",
};

const SUPPORTED_IMAGE_MIMES = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

/** 解析可上传图片 MIME；兼容 Android 空 type 文件，拦截 HEIC 等不支持格式。 */
export function resolveImageMime(file: File): {
  kind: "ok" | "unsupported" | "ignore";
  mime?: string;
} {
  const raw = file.type.split(";")[0]?.trim().toLowerCase() ?? "";
  if (raw === "image/jpg") return { kind: "ok", mime: "image/jpeg" };
  if (SUPPORTED_IMAGE_MIMES.has(raw)) return { kind: "ok", mime: raw };
  const ext = file.name.split(".").pop()?.toLowerCase() ?? "";
  if ((!raw || raw === "application/octet-stream") && ext in EXT_IMAGE_MIME) {
    return { kind: "ok", mime: EXT_IMAGE_MIME[ext] };
  }
  if (raw.startsWith("image/") || ext === "heic" || ext === "heif" || ext === "avif") {
    return { kind: "unsupported" };
  }
  return { kind: "ignore" };
}

const MAX_SAVED_SELECTIONS = 64;

export interface SavedSelection {
  start: number;
  end: number;
  text: string;
}

const savedSelections = new Map<string, SavedSelection>();

const clampRange = (n: number, min: number, max: number) => Math.max(min, Math.min(max, n));

/** 按会话记录草稿光标与选区，切换会话或失焦后可原位恢复。 */
export function rememberSelection(sid: string, start: number, end: number, text: string) {
  if (!text) {
    savedSelections.delete(sid);
    return;
  }
  const len = text.length;
  savedSelections.delete(sid);
  savedSelections.set(sid, {
    start: clampRange(start, 0, len),
    end: clampRange(end, 0, len),
    text,
  });
  if (savedSelections.size > MAX_SAVED_SELECTIONS) {
    const oldest = savedSelections.keys().next().value;
    if (oldest !== undefined) savedSelections.delete(oldest);
  }
}

export function readSavedSelection(sid: string): SavedSelection | undefined {
  return savedSelections.get(sid);
}

export function clearSavedSelection(sid: string) {
  savedSelections.delete(sid);
}

export function recordElementSelection(sid: string, el: HTMLTextAreaElement | null) {
  if (!el) return;
  rememberSelection(
    sid,
    el.selectionStart ?? el.value.length,
    el.selectionEnd ?? el.value.length,
    el.value,
  );
}

/** 在指定光标或选区处插入引用片段并自动补空白分隔，返回新文本与新光标位置。 */
export function insertAtSelection(
  text: string,
  snippet: string,
  range: { start: number; end: number },
): { text: string; pos: number } {
  const start = clampRange(range.start, 0, text.length);
  const end = clampRange(range.end, start, text.length);
  const before = text.slice(0, start);
  const after = text.slice(end);
  const lead = before && !/\s$/.test(before) ? " " : "";
  const trail = after && !/^\s/.test(after) ? " " : "";
  return {
    text: `${before}${lead}${snippet}${trail}${after}`,
    pos: before.length + lead.length + snippet.length,
  };
}

/** 计算覆盖式软键盘占据的底部高度（排除双指缩放与原生 adjustResize）。 */
export function computeKeyboardInset(
  innerHeight: number,
  vv: Pick<VisualViewport, "height" | "offsetTop" | "scale"> | null | undefined,
): number {
  if (!vv) return 0;
  const raw = innerHeight - vv.height - vv.offsetTop;
  return (vv.scale ?? 1) <= 1.05 && raw > 48 ? Math.round(raw) : 0;
}

/** 读取图片文件为 base64（不含 data: 前缀）。 */
export function readImage(file: File, mimeOverride?: string): Promise<ImageAttachment | null> {
  return new Promise((resolve) => {
    const reader = new FileReader();
    reader.onload = () => {
      const url = typeof reader.result === "string" ? reader.result : "";
      const comma = url.indexOf(",");
      resolve(
        comma < 0
          ? null
          : {
              name: file.name || "粘贴的图片.png",
              mime_type: mimeOverride || file.type || "image/png",
              data_base64: url.slice(comma + 1),
            },
      );
    };
    reader.onerror = () => resolve(null);
    reader.readAsDataURL(file);
  });
}
