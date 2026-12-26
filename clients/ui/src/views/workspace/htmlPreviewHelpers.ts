// HTML 双缓冲预览纯辅助函数与共享类型：外链/本地链接安全校验、BiDi 过滤与代理对安全截断。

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

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/g;
const BIDI_CONTROL_RE = /[\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;
const MAX_PREVIEW_HREF_LEN = 2048;
const MAX_BLOCKED_HREF_LEN = 512;

export const SWAP_TIMEOUT_MS = 5000;
export const SCROLL_RESTORE_WAIT_MS = 180;

/** 仅放行显式 `http:` / `https:` 无凭据绝对外链，拒绝凭据钓鱼链接、危险协议与超长/畸形输入。 */
export function sanitizeExternalPreviewUrl(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  const cleaned = raw.replace(CONTROL_CHAR_RE, "").replace(BIDI_CONTROL_RE, "").trim();
  if (!cleaned || cleaned.length > MAX_PREVIEW_HREF_LEN) return null;
  try {
    const parsed = new URL(cleaned);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (parsed.username || parsed.password || !parsed.hostname.replace(/\.$/, "").trim()) {
      return null;
    }
    return parsed.href;
  } catch {
    return null;
  }
}

/** 仅放行无协议、无 BiDi 控制符、非绝对路径、非控制字符且长度受限的相对本地链接候选。 */
export function sanitizeLocalPreviewHref(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  if (raw.replace(BIDI_CONTROL_RE, "") !== raw) return null;
  const cleaned = raw.replace(CONTROL_CHAR_RE, "").trim();
  if (
    !cleaned ||
    cleaned.length > MAX_PREVIEW_HREF_LEN ||
    cleaned.startsWith("#") ||
    /^(?:[a-zA-Z][a-zA-Z0-9+.-]*:|[/\\~])/.test(cleaned)
  ) {
    return null;
  }
  return cleaned;
}

export function clampBlockedHref(raw: unknown): string {
  const cleaned = String(raw ?? "")
    .replace(CONTROL_CHAR_RE, "")
    .replace(BIDI_CONTROL_RE, "")
    .trim();
  return cleaned.length > MAX_BLOCKED_HREF_LEN
    ? `${sliceUtf16Safe(cleaned, MAX_BLOCKED_HREF_LEN)}…`
    : cleaned;
}

export function postToFrame(frame: HTMLIFrameElement | null, message: Record<string, unknown>) {
  try {
    frame?.contentWindow?.postMessage(message, "*");
  } catch {
    // 沙箱帧卸载或受限时静默忽略。
  }
}
