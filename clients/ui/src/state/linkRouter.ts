// 统一链接路由：普通网页与直接下载经安全校验后交由本机系统浏览器打开；本地文件直达「文件」标签页。

import { isOnThisMachine, openExternalUrl } from "./connection";
import { parseSafeHttpUrl } from "./format";
import { toast, useMesh } from "./store";
import { copyText, openWorkspaceFile } from "./ui";

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/;
const DANGEROUS_SCHEME_RE = /^(javascript|vbscript|data|blob):/i;
const EXTERNAL_NON_WEB_SCHEME_RE = /^(mailto|tel):/i;
const BARE_FILE_LINE_RE =
  /^(?:[^:/\\]+\.[a-zA-Z0-9]{1,12}|Makefile|Dockerfile|LICENSE|Containerfile|Justfile|Gemfile|Rakefile|Procfile|Vagrantfile):L?\d+(?::\d+|-L?\d+)?$/i;

function safeDecode(raw: string): string | null {
  let decoded = raw;
  try {
    decoded = decodeURIComponent(raw);
  } catch {
    decoded = raw;
  }
  if (CONTROL_CHAR_RE.test(decoded)) return null;
  return decoded;
}

function isPrivateV4(first: number, second: number): boolean {
  return (
    first === 0 ||
    first === 10 ||
    first === 127 ||
    (first === 169 && second === 254) ||
    (first === 172 && second >= 16 && second <= 31) ||
    (first === 192 && second === 168)
  );
}

/** `::ffff:` 仅在后面是私网或回环 IPv4 时视为本机地址。 */
function mappedV4Local(host: string): boolean | null {
  const dotted = /^\[::ffff:(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})\]$/i.exec(host);
  if (dotted) {
    const nums = [1, 2, 3, 4].map((i) => Number(dotted[i]));
    if (nums.some((n) => n > 255)) return false;
    return isPrivateV4(nums[0] ?? 0, nums[1] ?? 0);
  }
  const hex = /^\[::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})\]$/i.exec(host);
  if (!hex?.[1] || !hex[2]) return null;
  const hi = Number.parseInt(hex[1], 16);
  return isPrivateV4(hi >> 8, hi & 0xff);
}

function hubLocalHost(hostname: string): boolean {
  const host = hostname.replace(/\.$/, "").toLowerCase();
  if (!host || host === "localhost" || host.endsWith(".localhost") || host.endsWith(".local"))
    return true;
  const mapped = mappedV4Local(host);
  if (mapped !== null) return mapped;
  if (/^\[(?:::\]|::1\]|f[cd]|fe[89ab])/.test(host)) return true;
  if (!host.includes(".") && !host.startsWith("[")) return true;
  const ip = /^(\d+)\.(\d+)\.\d+\.\d+$/.exec(host);
  if (!ip) return false;
  return isPrivateV4(Number(ip[1]), Number(ip[2]));
}

/** 回环和内网地址仅归属 Hub 宿主机，非同机客户端不可直接外部打开。 */
export function canOpenDownloadOnClient(raw: string): boolean {
  const url = parseSafeHttpUrl(raw);
  if (!url) return false;
  if (!hubLocalHost(url.hostname)) return true;
  const state = useMesh.getState();
  return isOnThisMachine(state.hubs.find((hub) => hub.hubId === state.hubId));
}

/** 规范化相对路径（解析 `.` 与 `..`）；若向上越出工作区根目录则返回 null。 */
export function normalizeRelativePath(parts: string[]): string | null {
  const stack: string[] = [];
  for (const raw of parts) {
    const seg = raw.trim();
    if (!seg || seg === ".") continue;
    if (seg === "..") {
      if (stack.length === 0) return null;
      stack.pop();
      continue;
    }
    stack.push(seg);
  }
  return stack.length > 0 ? stack.join("/") : null;
}

/** 判断路径是否为宿主机绝对路径或 `~/` 主目录路径。 */
export function isAbsoluteFilePath(path: string): boolean {
  const s = path.trim();
  return s.startsWith("/") || s.startsWith("~/") || /^[a-zA-Z]:\//.test(s);
}

/** 将相对路径（允许 `../` 向上跳出）基于宿主机绝对目录解析为规范化绝对路径。 */
export function resolveRelativeFromDir(relPath: string, absDir: string): string | null {
  const baseNorm = absDir.replace(/\\/g, "/").replace(/\/+$/, "").trim();
  const cleaned = relPath.replace(/\\/g, "/").trim();
  if (!cleaned || !baseNorm || !isAbsoluteFilePath(baseNorm)) return null;
  const driveMatch = /^([a-zA-Z]:)\/(.*)$/.exec(baseNorm);
  const prefix = driveMatch?.[1] ? `${driveMatch[1]}/` : baseNorm.startsWith("~/") ? "~/" : "/";
  const body = driveMatch?.[2]
    ? driveMatch[2]
    : baseNorm.startsWith("~/")
      ? baseNorm.slice(2)
      : baseNorm.slice(1);
  const baseParts = body ? body.split("/") : [];
  const resolved = normalizeRelativePath([...baseParts, ...cleaned.split("/")]);
  return resolved ? `${prefix}${resolved}` : null;
}

/** 解析已完成解码且已剥离查询/锚点的相对路径（不再二次拆 `[?#]`，保留字面 `#`/`?` 文件名）。 */
function resolveDecodedRelativePath(decodedPath: string, baseFilePath?: string): string | null {
  const cleaned = decodedPath.replace(/\\/g, "/").trim();
  if (!cleaned || isAbsoluteFilePath(cleaned)) {
    return null;
  }
  const baseNorm = baseFilePath?.replace(/\\/g, "/").trim() ?? "";
  if (baseNorm && isAbsoluteFilePath(baseNorm)) {
    const driveMatch = /^([a-zA-Z]:)\/(.*)$/.exec(baseNorm);
    const prefix = driveMatch?.[1] ? `${driveMatch[1]}/` : baseNorm.startsWith("~/") ? "~/" : "/";
    const body = driveMatch?.[2]
      ? driveMatch[2]
      : baseNorm.startsWith("~/")
        ? baseNorm.slice(2)
        : baseNorm.slice(1);
    const dirParts = body.split("/").slice(0, -1);
    const resolved = normalizeRelativePath([...dirParts, ...cleaned.split("/")]);
    return resolved ? `${prefix}${resolved}` : null;
  }
  const baseParts = baseNorm ? baseNorm.split("/").slice(0, -1) : [];
  return normalizeRelativePath([...baseParts, ...cleaned.split("/")]);
}

/** 结合当前预览文件路径（如有）把 Markdown 相对路径解析为工作区根相对路径（外部绝对基路径下则解析为绝对路径）。 */
export function resolveRelativeWorkspacePath(
  rawPath: string,
  baseFilePath?: string,
): string | null {
  const decoded = safeDecode(rawPath.split(/[?#]/)[0] ?? "");
  if (decoded === null) return null;
  return resolveDecodedRelativePath(decoded, baseFilePath);
}

/** URL 的查询和片段必须在解码前剥离，保留文件名中的字面 #、? 与 %。 */
function decodeLocalPath(text: string): string | null {
  if (!text || CONTROL_CHAR_RE.test(text)) return null;
  if (/^file:/i.test(text)) {
    let parsed: URL;
    try {
      parsed = new URL(text);
    } catch {
      return null;
    }
    const host = parsed.hostname.toLowerCase();
    if (host && host !== "localhost") return null;
    text = parsed.pathname;
    if (/^\/[a-zA-Z]:\//.test(text)) text = text.slice(1);
  }

  const decodedPath = safeDecode(text);
  if (decodedPath === null) return null;
  return decodedPath.replace(/\\/g, "/");
}

export function resolveWorkspaceImageRef(src: string, baseFilePath?: string): string | null {
  const path = decodeLocalPath(src.trim().split(/[?#]/)[0] ?? "");
  if (!path) return null;
  return isAbsoluteFilePath(path) ? path : resolveDecodedRelativePath(path, baseFilePath);
}

function parseFileTarget(rawHref: string): {
  path: string;
  line?: number;
  endLine?: number;
} {
  let text = rawHref.trim();
  let line: number | undefined;
  let endLine: number | undefined;

  const hashIdx = text.indexOf("#");
  if (hashIdx >= 0) {
    const frag = text.slice(hashIdx + 1);
    text = text.slice(0, hashIdx);
    const lineMatch = /^L?(\d+)(?:-L?(\d+))?$/i.exec(frag.trim());
    if (lineMatch) {
      const start = Number(lineMatch[1]);
      if (Number.isFinite(start) && start > 0) {
        line = start;
        if (lineMatch[2]) {
          const end = Number(lineMatch[2]);
          if (Number.isFinite(end) && end >= start) endLine = end;
        }
      }
    }
  }

  const queryIdx = text.indexOf("?");
  if (queryIdx >= 0) {
    text = text.slice(0, queryIdx);
  }

  const decodedPath = decodeLocalPath(text);
  if (!decodedPath) return { path: "", line, endLine };
  text = decodedPath;

  // 支持 `foo.rs:120`、`foo.rs:120:4`、`foo.rs:10-20` 或 `foo.rs:L10-L20` 行号后缀（跳过 Windows 盘符 `C:/`）。
  if (line === undefined) {
    const colonMatch = /^(.*[^/]):L?(\d+)(?::\d+|-L?(\d+))?$/i.exec(text);
    if (colonMatch?.[1] && colonMatch[2]) {
      const parsed = Number(colonMatch[2]);
      if (Number.isFinite(parsed) && parsed > 0) {
        text = colonMatch[1];
        line = parsed;
        if (colonMatch[3]) {
          const parsedEnd = Number(colonMatch[3]);
          if (Number.isFinite(parsedEnd) && parsedEnd >= parsed) endLine = parsedEnd;
        }
      }
    }
  }

  return { path: text.trim(), line, endLine };
}

/** 统一处理对话或 Markdown 文件预览中的任意链接点击。 */
export function handleMarkdownLink(sessionId: string, rawHref: string, baseFilePath?: string) {
  const href = rawHref.trim();
  if (!href || CONTROL_CHAR_RE.test(href) || DANGEROUS_SCHEME_RE.test(href)) return;

  // 纯页内锚点（例如 `#section-1`）暂不跳离当前视图。
  if (href.startsWith("#")) return;

  if (/^https?:\/\//i.test(href)) {
    const url = parseSafeHttpUrl(href);
    if (!url) return;
    if (!canOpenDownloadOnClient(url.href)) {
      toast("该链接属于 Hub 本地地址，无法在当前 Link 打开", "alert", "", "error");
      return;
    }
    openExternalUrl(url.href);
    return;
  }

  if (EXTERNAL_NON_WEB_SCHEME_RE.test(href)) {
    copyText(href, "已复制链接");
    return;
  }

  // 其余未知协议不按文件路径误解析，但允许 `README.md:42`、`Makefile:42`、`foo.rs:L10-L20` 这类无斜杠文件行号写法。
  const looksLikeFileLine = BARE_FILE_LINE_RE.test(href);
  if (
    !looksLikeFileLine &&
    /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(href) &&
    !/^file:/i.test(href) &&
    !/^[a-zA-Z]:[\\/]/.test(href)
  ) {
    copyText(href, "已复制链接");
    return;
  }

  const target = parseFileTarget(href);
  if (!target.path) return;

  const session = useMesh.getState().sessions.find((s) => s.id === sessionId);
  const cwd = session?.cwd?.replace(/\\/g, "/").replace(/\/+$/, "") ?? "";
  const isAbs = isAbsoluteFilePath(target.path);

  if (isAbs) {
    if (cwd && target.path.startsWith(`${cwd}/`)) {
      const tail = target.path.slice(cwd.length + 1);
      const rel = normalizeRelativePath(tail.split("/"));
      if (rel) {
        openWorkspaceFile(sessionId, rel, target.line, target.endLine);
        return;
      }
      const absResolved = resolveRelativeFromDir(tail, cwd);
      if (absResolved) {
        openWorkspaceFile(sessionId, absResolved, target.line, target.endLine);
        return;
      }
    }
    // 项目外绝对路径直交 Hub 敏感凭据校验后只读预览。
    openWorkspaceFile(sessionId, target.path, target.line, target.endLine);
    return;
  }

  const hasAbsBase = Boolean(baseFilePath && isAbsoluteFilePath(baseFilePath));
  if (!hasAbsBase && !cwd) {
    copyText(target.path, "当前会话未绑定项目目录，已复制路径");
    return;
  }

  const resolved = resolveDecodedRelativePath(target.path, baseFilePath);
  if (resolved) {
    openWorkspaceFile(sessionId, resolved, target.line, target.endLine);
    return;
  }
  // 相对路径含 `../` 跳出当前项目根时，基于当前会话工作目录还原为宿主机绝对路径交给 Hub 校验。
  const baseDir =
    baseFilePath && !hasAbsBase && cwd
      ? `${cwd}/${baseFilePath.replace(/\\/g, "/").split("/").slice(0, -1).join("/")}`.replace(
          /\/+$/,
          "",
        )
      : cwd;
  const externalAbs = baseDir ? resolveRelativeFromDir(target.path, baseDir) : null;
  if (externalAbs) {
    openWorkspaceFile(sessionId, externalAbs, target.line, target.endLine);
    return;
  }
  toast("文件路径无效", "alert", "", "error");
}
