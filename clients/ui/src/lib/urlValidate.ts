// 零状态 URL 安全校验与中继地址归一化纯工具（对齐后端 validate_relay_url，供 format.ts 复用）。

const UNSAFE_URL_CHAR_RE =
  /[\u0000-\u001f\u007f-\u009f\u00ad\u061c\u200b-\u200f\u2028-\u202e\u2060-\u2064\u2066-\u2069\ufeff]/;
const ASCII_EDGE_WS_RE = /^[ \t\n\r\f]+|[ \t\n\r\f]+$/g;
const ASCII_HOSTNAME_RE = /^[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.?$/;

const trimAsciiWs = (raw: string): string => raw.replace(ASCII_EDGE_WS_RE, "");

function isValidIpv6Inner(inner: string): boolean {
  try {
    new URL(`http://[${inner}]/`);
    return true;
  } catch {
    return false;
  }
}

function parseStrictPort(portText: string): number | null {
  if (!/^\d+$/.test(portText)) return null;
  const num = Number(portText);
  return num >= 1 && num <= 65535 ? num : null;
}

function parseHostPort(
  raw: string,
  opts: { strictAsciiHost: boolean; allowTrailingDot: boolean },
): { host: string; canonicalHost: string; port: number | null } | null {
  if (!raw || raw.startsWith(":") || /\s/.test(raw)) return null;
  if (raw.startsWith("[")) {
    const closeIdx = raw.indexOf("]");
    if (closeIdx <= 1) return null;
    const inner = raw.slice(1, closeIdx);
    if (!isValidIpv6Inner(inner)) return null;
    const rest = raw.slice(closeIdx + 1);
    if (!rest) return { host: inner, canonicalHost: `[${inner}]`, port: null };
    if (!rest.startsWith(":")) return null;
    const port = parseStrictPort(rest.slice(1));
    return port === null ? null : { host: inner, canonicalHost: `[${inner}]`, port };
  }
  const colonIdx = raw.indexOf(":");
  const host = colonIdx >= 0 ? raw.slice(0, colonIdx) : raw;
  if (
    !host ||
    host.startsWith(".") ||
    host.includes("..") ||
    (!opts.allowTrailingDot && host.endsWith("."))
  ) {
    return null;
  }
  if (opts.strictAsciiHost && !ASCII_HOSTNAME_RE.test(host)) return null;
  if (colonIdx < 0) return { host, canonicalHost: host, port: null };
  const port = parseStrictPort(raw.slice(colonIdx + 1));
  return port === null ? null : { host, canonicalHost: host, port };
}

function isLoopbackRelayHost(host: string): boolean {
  // 与后端 is_loopback_host 对齐：不剥离尾随点，拒绝 ws://localhost./ws 与 ws://127.0.0.1./ws。
  const bare = host.toLowerCase();
  if (bare === "localhost") return true;
  const v4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(bare);
  if (v4) {
    const octets = [1, 2, 3, 4].map((i) => Number(v4[i]));
    return octets.every((n) => n <= 255) && octets[0] === 127;
  }
  if (bare.includes(":")) {
    try {
      const norm = new URL(`http://[${bare}]/`).hostname.toLowerCase();
      return norm === "[::1]" || /^\[::ffff:7f[0-9a-f]{2}:[0-9a-f]{1,4}\]$/.test(norm);
    } catch {
      return false;
    }
  }
  return false;
}

/** 校验并解析安全的外部 HTTP(S) URL（先剥离首尾 ASCII 空白，再拦截控制/零宽/BiDi、缺失 `://`、空/零/越界端口与凭证）。 */
export function parseSafeHttpUrl(raw: string): URL | null {
  if (!raw) return null;
  const clean = trimAsciiWs(raw);
  if (!clean || UNSAFE_URL_CHAR_RE.test(clean) || !/^https?:\/\//i.test(clean)) return null;
  const after = clean.slice(clean.indexOf("://") + 3);
  if (!after || after.startsWith("/") || after.startsWith("\\")) return null;
  const pathIdx = after.search(/[/?#\\]/);
  const authority = pathIdx === -1 ? after : after.slice(0, pathIdx);
  if (!authority || authority.includes("@")) return null;
  if (!parseHostPort(authority, { strictAsciiHost: false, allowTrailingDot: true })) return null;
  try {
    const u = new URL(clean);
    if (!/^https?:$/.test(u.protocol) || u.username || u.password || u.port === "0") return null;
    if (u.hostname.endsWith("..")) return null;
    const host = u.hostname.replace(/\.$/, "").trim();
    if (!host || host.startsWith(".") || host.includes("..")) return null;
    return u;
  } catch {
    return null;
  }
}

/** 规范化中继地址展示与同步值（对齐后端 validate_relay_url）：拒反斜杠/控制/非 ASCII 主机与非回环 ws://，去默认端口与前导零。 */
export function normalizeRelayUrl(raw: string | null | undefined): string {
  if (typeof raw !== "string" || !raw) return "";
  const trimmed = trimAsciiWs(raw);
  if (!trimmed || trimmed !== trimmed.trim() || UNSAFE_URL_CHAR_RE.test(trimmed)) return "";
  if (trimmed.includes("\\")) return "";
  const noQueryHash = trimmed.split(/[?#]/)[0] ?? "";
  const schemeMatch = /^(wss?):\/\//i.exec(noQueryHash);
  if (!schemeMatch) return "";
  const scheme = schemeMatch[1]!.toLowerCase();
  const after = noQueryHash.slice(schemeMatch[0].length);
  const slashIdx = after.indexOf("/");
  const authority = slashIdx === -1 ? after : after.slice(0, slashIdx);
  const path = slashIdx === -1 ? "" : after.slice(slashIdx);
  if (!authority || /\s/.test(authority) || /\s/.test(path) || /[^\x21-\x7e]/.test(path)) return "";
  const atIdx = authority.lastIndexOf("@");
  const rawHostPort = atIdx !== -1 ? authority.slice(atIdx + 1) : authority;
  const parsed = parseHostPort(rawHostPort, { strictAsciiHost: true, allowTrailingDot: true });
  if (!parsed) return "";
  if (scheme === "ws" && !isLoopbackRelayHost(parsed.host)) return "";
  const defaultPort = scheme === "wss" ? 443 : 80;
  const portText = parsed.port !== null && parsed.port !== defaultPort ? `:${parsed.port}` : "";
  return `${scheme}://${parsed.canonicalHost}${portText}${path}`.replace(/\/+$/, "");
}

const BIDI_DISPLAY_RE = /[\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;
const BIDI_STRIP_RE = /[\u00ad\u061c\u200b-\u200f\u2028-\u202e\u2060-\u2064\u2066-\u2069\ufeff]/g;

/** 将 BiDi 方向控制字符转义为 `[U+XXXX]` 可见标记，配合 `<bdi>` 隔离渲染。 */
export function safeBidiText(text: string): string {
  return text.replace(
    BIDI_DISPLAY_RE,
    (ch) => `[U+${(ch.codePointAt(0) ?? 0).toString(16).toUpperCase().padStart(4, "0")}]`,
  );
}

/** 构造插入聊天输入框的工作区文件引用（剥离 BiDi 与换行，含可选行号范围）。 */
export function formatFileMention(path: string, line?: number, endLine?: number): string {
  const safePath = path.replace(BIDI_STRIP_RE, "").replace(/[\r\n]+/g, " ");
  const start = line !== undefined && Number.isFinite(line) ? Math.floor(line) : 0;
  if (start <= 0) return `@${safePath}`;
  if (endLine !== undefined && Number.isFinite(endLine) && Math.floor(endLine) > start) {
    return `@${safePath}:L${start}-L${Math.floor(endLine)}`;
  }
  return `@${safePath}:L${start}`;
}
