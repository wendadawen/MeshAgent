// 统一链接路由：普通网页与直接下载经安全校验后交由本机系统浏览器打开；本地文件直达「文件」标签页。

import { isOnThisMachine, openExternalUrl } from "./connection";
import { toast, useMesh } from "./store";
import { copyText, openWorkspaceFile } from "./ui";

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/;
const DANGEROUS_SCHEME_RE = /^(javascript|vbscript|data|blob):/i;
const EXTERNAL_NON_WEB_SCHEME_RE = /^(mailto|tel):/i;

function parseSafeHttpUrl(raw: string): URL | null {
  const clean = raw.trim();
  if (!clean || CONTROL_CHAR_RE.test(clean)) return null;
  try {
    const u = new URL(clean);
    const bad = !/^https?:$/.test(u.protocol) || u.username || u.password;
    return bad || !u.hostname.replace(/\.$/, "").trim() ? null : u;
  } catch {
    return null;
  }
}

function safeDecode(raw: string): string {
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

function hubLocalHost(hostname: string): boolean {
  const host = hostname.replace(/\.$/, "");
  if (!host || host === "localhost" || host.endsWith(".localhost") || host.endsWith(".local"))
    return true;
  if (/^\[(?:::1?\]|::ffff:|f[cd]|fe[89ab])/.test(host)) return true;
  if (!host.includes(".") && !host.startsWith("[")) return true;
  const ip = /^(\d+)\.(\d+)\.\d+\.\d+$/.exec(host);
  if (!ip) return false;
  const first = Number(ip[1]);
  const second = Number(ip[2]);
  return (
    first === 0 ||
    first === 10 ||
    first === 127 ||
    (first === 169 && second === 254) ||
    (first === 172 && second >= 16 && second <= 31) ||
    (first === 192 && second === 168)
  );
}

/** 回环和内网地址仅归属 Hub 宿主机，非同机客户端不可直接外部打开。 */
export function canOpenDownloadOnClient(raw: string): boolean {
  const url = parseSafeHttpUrl(raw);
  if (!url) return false;
  if (!hubLocalHost(url.hostname)) return true;
  const state = useMesh.getState();
  return isOnThisMachine(state.hubs.find((hub) => hub.hubId === state.hubId));
}

/** 安装包、压缩包等直接下载地址由当前设备的系统浏览器处理。 */
export function directDownloadUrl(raw: string, currentPageUrl?: string): string | null {
  const url = parseSafeHttpUrl(raw);
  if (!url || !canOpenDownloadOnClient(url.href)) return null;
  try {
    // 已打开的同源页面可能依赖 Hub 浏览器的登录态，继续在当前浏览器下载。
    if (currentPageUrl && new URL(currentPageUrl).origin === url.origin) {
      return null;
    }
    const path = safeDecode(url.pathname).toLowerCase();
    if (
      /\.(?:dmg|pkg|apk|ipa|exe|msi|msix|appimage|deb|rpm|iso|zip|7z|rar|tar|tgz|gz|bz2|xz|zst|docx|xlsx|pptx)$/.test(
        path,
      ) ||
      (url.hostname === "github.com" &&
        /^\/[^/]+\/[^/]+\/releases\/(?:latest\/)?download\//.test(path))
    ) {
      return url.href;
    }
  } catch {
    // 非 HTTP(S) 地址继续按原有链接规则处理。
  }
  return null;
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

/** 结合当前预览文件路径（如有）把 Markdown 相对路径解析为工作区根相对路径（外部绝对基路径下则解析为绝对路径）。 */
export function resolveRelativeWorkspacePath(
  rawPath: string,
  baseFilePath?: string,
): string | null {
  const cleaned = safeDecode(rawPath.split(/[?#]/)[0] ?? "")
    .replace(/\\/g, "/")
    .trim();
  if (!cleaned) return null;
  if (isAbsoluteFilePath(cleaned)) {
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

  if (/^file:\/\//i.test(text)) {
    text = text.replace(/^file:\/\/localhost/i, "").replace(/^file:\/\//i, "");
    if (/^\/[a-zA-Z]:\//.test(text)) {
      text = text.slice(1);
    }
  }

  text = safeDecode(text).replace(/\\/g, "/");

  // 支持 `foo.rs:120` 或 `foo.rs:120:4` 行号后缀（跳过 Windows 盘符 `C:/`）。
  if (line === undefined) {
    const colonMatch = /^(.*[^/]):(\d+)(?::\d+)?$/.exec(text);
    if (colonMatch?.[1] && colonMatch[2]) {
      const parsed = Number(colonMatch[2]);
      if (Number.isFinite(parsed) && parsed > 0) {
        text = colonMatch[1];
        line = parsed;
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
      toast("该链接属于 Hub 主机本地地址，无法在当前设备打开", "alert", "", "error");
      return;
    }
    openExternalUrl(directDownloadUrl(url.href) ?? url.href);
    return;
  }

  if (EXTERNAL_NON_WEB_SCHEME_RE.test(href)) {
    copyText(href, "已复制链接");
    return;
  }

  // 其余未知协议不按文件路径误解析，但允许 `README.md:42` / `foo.rs:10-20` 这类无斜杠文件行号写法。
  const looksLikeFileLine = /^[^:/\\]+\.[a-zA-Z0-9]{1,12}:\d+(?::\d+)?(?:-L?\d+)?$/i.test(href);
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
      const rel = normalizeRelativePath(target.path.slice(cwd.length + 1).split("/"));
      if (rel) {
        openWorkspaceFile(sessionId, rel, target.line, target.endLine);
        return;
      }
    }
    // 项目外绝对路径（如 Agy 报告、计划文档或会话提及文件）直交 Hub 受控只读鉴权与预览。
    openWorkspaceFile(sessionId, target.path, target.line, target.endLine);
    return;
  }

  if (baseFilePath && isAbsoluteFilePath(baseFilePath)) {
    const extTarget = resolveRelativeWorkspacePath(target.path, baseFilePath);
    if (extTarget) {
      openWorkspaceFile(sessionId, extTarget, target.line, target.endLine);
      return;
    }
  }

  if (!cwd) {
    copyText(target.path, "当前会话未绑定项目目录，已复制路径");
    return;
  }

  const rel = resolveRelativeWorkspacePath(target.path, baseFilePath);
  if (!rel) {
    toast("路径超出当前项目目录", "alert", "", "error");
    return;
  }
  openWorkspaceFile(sessionId, rel, target.line, target.endLine);
}
