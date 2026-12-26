// HTML 双缓冲预览纯辅助函数与共享类型：外链/本地链接安全校验、隐藏字符过滤、滚动钳制与受控快捷键提取。

import { sliceUtf16Safe } from "../../lib/format";
import type { HtmlPreviewResource } from "./usePreviewAssets";

export interface BufferSlot {
  key: number;
  resource: HtmlPreviewResource;
}

export interface LinkPrompt {
  kind: "external" | "local" | "blocked";
  url: string;
}

export interface PendingSwap {
  slotIdx: 0 | 1;
  key: number;
  loaded: boolean;
  swapped: boolean;
  scrollTimer: ReturnType<typeof setTimeout> | null;
  swapTimer: ReturnType<typeof setTimeout> | null;
  raf1: number | null;
  raf2: number | null;
}

export interface PreviewShortcutPayload {
  key: string;
  code: string;
  metaKey: boolean;
  ctrlKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
}

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/g;
const HIDDEN_CONTROL_RE = /[\u061c\u200b-\u200f\u202a-\u202e\u2060-\u2069\ufeff]/;
const HIDDEN_CONTROL_GLOBAL_RE = /[\u061c\u200b-\u200f\u202a-\u202e\u2060-\u2069\ufeff]/g;
const ENCODED_SLASH_RE = /%(?:2f|5c)/i;
const BAD_LOCAL_PREFIX_RE = /^(?:[a-zA-Z][a-zA-Z0-9+.-]*:|[/\\~])/;
const MAX_PREVIEW_HREF_LEN = 2048;
const MAX_BLOCKED_HREF_LEN = 512;
const MAX_DECODE_PASSES = 3;

export const MAX_PREVIEW_SCROLL = 1_000_000;
export const SWAP_TIMEOUT_MS = 5000;
export const SCROLL_RESTORE_WAIT_MS = 180;

function isBlockedIpv4(host: string): boolean {
  const parts = host.split(".");
  if (parts.length !== 4) return false;
  const nums = parts.map((p) => Number(p));
  if (nums.some((n) => !Number.isInteger(n) || n < 0 || n > 255)) return false;
  const [a, b] = nums;
  if (a === 127 || a === 0) return true;
  if (a === 169 && b === 254) return true;
  return false;
}

function isBlockedPreviewHost(rawHostname: string): boolean {
  const host = rawHostname
    .toLowerCase()
    .replace(/\.$/, "")
    .replace(/^\[|\]$/g, "")
    .trim();
  if (!host) return true;
  if (host === "localhost" || host.endsWith(".localhost")) return true;
  if (host === "::" || host === "::1" || host.startsWith("fe80:")) return true;
  if (isBlockedIpv4(host)) return true;
  if (host.startsWith("::ffff:")) {
    const mapped = host.slice("::ffff:".length);
    if (isBlockedIpv4(mapped)) return true;
    const hexParts = mapped.split(":");
    if (hexParts.length === 2) {
      const hi = Number.parseInt(hexParts[0]!, 16);
      const lo = Number.parseInt(hexParts[1]!, 16);
      if (Number.isInteger(hi) && Number.isInteger(lo)) {
        const a = (hi >> 8) & 0xff;
        const b = hi & 0xff;
        if (a === 127 || a === 0 || (a === 169 && b === 254)) return true;
      }
    }
  }
  return false;
}

function decodeRepeatedly(value: string): string | null {
  let current = value;
  for (let i = 0; i < MAX_DECODE_PASSES; i += 1) {
    let next: string;
    try {
      next = decodeURIComponent(current);
    } catch {
      return null;
    }
    if (next === current) return current;
    current = next;
  }
  return current;
}

/** 仅放行显式 `http:` / `https:` 无凭据、无 BiDi/零宽控制符、非本机/链路本地/元数据的绝对外链。 */
export function sanitizeExternalPreviewUrl(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  if (HIDDEN_CONTROL_RE.test(raw)) return null;
  const cleaned = raw.replace(CONTROL_CHAR_RE, "").trim();
  if (!cleaned || cleaned.length > MAX_PREVIEW_HREF_LEN) return null;
  try {
    const parsed = new URL(cleaned);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (parsed.username || parsed.password) return null;
    if (isBlockedPreviewHost(parsed.hostname)) return null;
    return parsed.href;
  } catch {
    return null;
  }
}

/** 仅放行无协议、无 BiDi/零宽/控制符、无编码斜杠且解码后仍为相对路径的本地链接候选。 */
export function sanitizeLocalPreviewHref(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  if (HIDDEN_CONTROL_RE.test(raw) || CONTROL_CHAR_RE.test(raw)) return null;
  const cleaned = raw.trim();
  if (
    !cleaned ||
    cleaned.length > MAX_PREVIEW_HREF_LEN ||
    cleaned.startsWith("#") ||
    ENCODED_SLASH_RE.test(cleaned) ||
    BAD_LOCAL_PREFIX_RE.test(cleaned)
  ) {
    return null;
  }
  const decoded = decodeRepeatedly(cleaned);
  if (decoded === null) return null;
  if (HIDDEN_CONTROL_RE.test(decoded) || CONTROL_CHAR_RE.test(decoded)) return null;
  const decodedTrimmed = decoded.trim();
  if (
    !decodedTrimmed ||
    decodedTrimmed.startsWith("#") ||
    BAD_LOCAL_PREFIX_RE.test(decodedTrimmed)
  ) {
    return null;
  }
  return cleaned;
}

/** 将任意被拦截的 `postMessage` 参数安全转为可展示文本，绝不因对象缺少 `toString` 抛错。 */
export function clampBlockedHref(raw: unknown): string {
  if (raw == null) return "";
  let text: string;
  if (typeof raw === "string") {
    text = raw;
  } else if (typeof raw === "number" || typeof raw === "boolean" || typeof raw === "bigint") {
    text = String(raw);
  } else {
    return "[无效链接]";
  }
  const cleaned = text.replace(CONTROL_CHAR_RE, "").replace(HIDDEN_CONTROL_GLOBAL_RE, "").trim();
  return cleaned.length > MAX_BLOCKED_HREF_LEN
    ? `${sliceUtf16Safe(cleaned, MAX_BLOCKED_HREF_LEN)}…`
    : cleaned;
}

export function clampPreviewScroll(rawX: unknown, rawY: unknown): { x: number; y: number } | null {
  const x = Number(rawX);
  const y = Number(rawY);
  if (!Number.isFinite(x) || !Number.isFinite(y)) return null;
  return {
    x: Math.min(MAX_PREVIEW_SCROLL, Math.max(0, x)),
    y: Math.min(MAX_PREVIEW_SCROLL, Math.max(0, y)),
  };
}

/** 仅允许从沙箱预览 iframe 透传退出全屏 / 命令面板 / 切换编辑器等无副作用宿主快捷键。 */
export function extractAllowedPreviewShortcut(
  data: Record<string, unknown>,
): PreviewShortcutPayload | null {
  const key = typeof data.key === "string" ? data.key : "";
  const lower = key.toLowerCase();
  const metaKey = Boolean(data.metaKey);
  const ctrlKey = Boolean(data.ctrlKey);
  const altKey = Boolean(data.altKey);
  const shiftKey = Boolean(data.shiftKey);
  const mod = metaKey || ctrlKey;
  const allowed =
    (key === "Escape" && !mod && !altKey) ||
    (mod && !altKey && !shiftKey && lower === "k") ||
    (mod && altKey && !shiftKey && lower === "e");
  if (!allowed) return null;
  return {
    key,
    code: typeof data.code === "string" ? data.code : "",
    metaKey,
    ctrlKey,
    altKey,
    shiftKey,
  };
}

export function postToFrame(frame: HTMLIFrameElement | null, message: Record<string, unknown>) {
  try {
    frame?.contentWindow?.postMessage(message, "*");
  } catch {
    // 沙箱帧卸载或受限时静默忽略。
  }
}

export function safeClosePort(port: MessagePort | null) {
  if (!port) return;
  port.onmessage = null;
  try {
    port.close();
  } catch {
    // 已关闭端口静默忽略。
  }
}

export function clearPendingSwapTimers(pending: PendingSwap | null) {
  if (!pending) return;
  if (pending.scrollTimer !== null) clearTimeout(pending.scrollTimer);
  if (pending.swapTimer !== null) clearTimeout(pending.swapTimer);
  if (pending.raf1 !== null) cancelAnimationFrame(pending.raf1);
  if (pending.raf2 !== null) cancelAnimationFrame(pending.raf2);
  pending.scrollTimer = pending.swapTimer = pending.raf1 = pending.raf2 = null;
}

export interface PromptThrottler {
  emit: (next: LinkPrompt) => void;
  setImmediate: (next: LinkPrompt | null) => void;
  clear: (notify: boolean) => void;
}

/** 链接提示去重与突发节流器：前 2 条不同提示即时显示，高频洪水按 150ms 窗口合并尾帧，避免 500 次全量重绘。 */
export function createPromptThrottler(
  onUpdate: (next: LinkPrompt | null) => void,
  windowMs = 150,
): PromptThrottler {
  let last: LinkPrompt | null = null;
  let pending: LinkPrompt | null = null;
  let burst = 0;
  let windowStart = 0;
  let timer: ReturnType<typeof setTimeout> | null = null;

  const stopTimer = () => {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
  };

  return {
    emit(next: LinkPrompt) {
      const prev = pending ?? last;
      if (prev && prev.kind === next.kind && prev.url === next.url) return;
      const now = Date.now();
      if (now - windowStart > windowMs) {
        windowStart = now;
        burst = 0;
      }
      if (burst < 2 && timer === null) {
        burst += 1;
        last = next;
        onUpdate(next);
        return;
      }
      pending = next;
      if (timer === null) {
        timer = setTimeout(() => {
          timer = null;
          const flushed = pending;
          pending = null;
          if (!flushed) return;
          last = flushed;
          windowStart = Date.now();
          burst = 1;
          onUpdate(flushed);
        }, windowMs);
      }
    },
    setImmediate(next: LinkPrompt | null) {
      stopTimer();
      pending = null;
      last = next;
      onUpdate(next);
    },
    clear(notify: boolean) {
      stopTimer();
      pending = null;
      last = null;
      burst = 0;
      windowStart = 0;
      if (notify) onUpdate(null);
    },
  };
}
