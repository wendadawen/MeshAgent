// 统一链接路由：普通网页与直接下载经安全校验后交由本机系统浏览器打开；本地文件直达「文件」标签页。

import { isOnThisMachine } from "./localHub";
import { openExternalUrl } from "./connection";
import { parseSafeHttpUrl } from "../lib/format";
import { toast, useMesh } from "./store";
import { copyText, openWorkspaceFile } from "./ui";

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/;
const BIDI_CHAR_RE = /[\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/;
const DANGEROUS_SCHEME_RE = /^(javascript|vbscript|data|blob):/i;
const EXTERNAL_NON_WEB_SCHEME_RE = /^(mailto|tel):/i;
const LINE_FRAG_RE = /^L?(\d+)(?:-L?(\d+))?$/i;
const QUERY_PARAM_RE = /^[a-zA-Z0-9_-]+=/;
const BARE_FILE_LINE_RE =
  /^(?:[^:/\\]+[\\/])*(?:[^:/\\]+\.[a-zA-Z0-9]{1,12}|Makefile|Dockerfile|LICENSE|Containerfile|Justfile|Gemfile|Rakefile|Procfile|Vagrantfile):L?\d+(?::\d+)?(?:-L?\d+(?::\d+)?)?(?:#.*)?$/i;
const BARE_FILE_LINE_HASH_RE =
  /^((?:[^:/\\]+[\\/])*(?:[^:/\\]+\.[a-zA-Z0-9]{1,12}|Makefile|Dockerfile|LICENSE|Containerfile|Justfile|Gemfile|Rakefile|Procfile|Vagrantfile):L?\d+(?::\d+)?(?:-L?\d+(?::\d+)?)?)#.*$/i;
const UTF8_PERCENT_UNIT_RE =
  /%[0-7][0-9a-fA-F]|%[cC][2-9a-fA-F]%[89aAbB][0-9a-fA-F]|%[dD][0-9a-fA-F]%[89aAbB][0-9a-fA-F]|%[eE][0-9a-fA-F]%[89aAbB][0-9a-fA-F]%[89aAbB][0-9a-fA-F]|%[fF][0-4]%[89aAbB][0-9a-fA-F]%[89aAbB][0-9a-fA-F]%[89aAbB][0-9a-fA-F]/g;

function safeDecode(raw: string, maxRounds = 1): string | null {
  let decoded = raw;
  for (let round = 0; round < maxRounds; round += 1) {
    let next = decoded;
    try {
      next = decodeURIComponent(decoded);
    } catch {
      // 同时包含中文/空格百分比编码与字面 `%` 时，按合法 UTF-8 序列逐段解码。
      next = decoded.replace(UTF8_PERCENT_UNIT_RE, (seq) => {
        try {
          return decodeURIComponent(seq);
        } catch {
          return seq;
        }
      });
    }
    if (CONTROL_CHAR_RE.test(next) || BIDI_CHAR_RE.test(next)) return null;
    if (next === decoded) break;
    decoded = next;
  }
  return decoded;
}

/** 指向本机自身的地址（`URL` 已把各种 IPv4 / IPv6 写法归一）。 */
function isLoopbackHost(hostname: string): boolean {
  const host = hostname.replace(/\.$/, "").toLowerCase();
  return (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host === "0.0.0.0" ||
    /^127(\.\d+){3}$/.test(host) ||
    host === "[::]" ||
    host === "[::1]" ||
    /^\[::ffff:7f[0-9a-f]{2}:[0-9a-f]{1,4}\]$/.test(host)
  );
}

/** 回环地址指的是 Hub 宿主机，非同机客户端打开只会访问到自己；局域网与内网地址照常交给本机。 */
export function canOpenDownloadOnClient(raw: string): boolean {
  const url = parseSafeHttpUrl(raw);
  if (!url) return false;
  if (!isLoopbackHost(url.hostname)) return true;
  const state = useMesh.getState();
  return isOnThisMachine(state.hubs.find((hub) => hub.hubId === state.hubId));
}

/** 规范化相对路径（按 `/` 与 `\` 拆分并解析 `.` 与 `..`）；若向上越出工作区根目录则返回 null。 */
export function normalizeRelativePath(parts: string[]): string | null {
  const stack: string[] = [];
  for (const rawPart of parts) {
    for (const seg of rawPart.split(/[\\/]/)) {
      if (!seg || seg === ".") continue;
      if (seg === "..") {
        if (stack.length === 0) return null;
        stack.pop();
        continue;
      }
      stack.push(seg);
    }
  }
  return stack.length > 0 ? stack.join("/") : null;
}

/** 去除目录尾部多余斜杠，同时保留 Unix 根目录 `/`、`~/` 主目录根与 Windows 盘符根 `C:/`。 */
function trimTrailingDirSlashes(dir: string): string {
  const norm = dir.replace(/\\/g, "/").trim();
  if (norm === "/") return "/";
  if (/^~\/+$/.test(norm)) return "~/";
  if (/^[a-zA-Z]:\/+$/.test(norm)) return `${norm.slice(0, 2)}/`;
  return norm.replace(/\/+$/, "");
}

/** 剥离 Windows 扩展长度前缀 `\\?\C:\...`（统一转为 `C:/...`）。 */
function stripWinExtendedPrefix(norm: string): string {
  return /^\/\/\?\/[a-zA-Z]:\//.test(norm) ? norm.slice(4) : norm;
}

/** 判断路径是否为宿主机绝对路径或 `~/` 主目录路径（拦截协议相对路径 `//host` 与 Windows UNC `\\host`，放行 `\\?\C:\`）。 */
export function isAbsoluteFilePath(path: string): boolean {
  const s = stripWinExtendedPrefix(path.replace(/\\/g, "/").trim());
  if (s.startsWith("//")) return false;
  return s.startsWith("/") || s.startsWith("~/") || /^[a-zA-Z]:\//.test(s);
}

function splitAbsoluteBase(absNorm: string): { prefix: string; body: string } {
  const clean = stripWinExtendedPrefix(absNorm);
  const driveMatch = /^([a-zA-Z]:)\/(.*)$/.exec(clean);
  if (driveMatch) return { prefix: `${driveMatch[1]!}/`, body: driveMatch[2]! };
  if (clean.startsWith("~/")) return { prefix: "~/", body: clean.slice(2) };
  return { prefix: "/", body: clean.slice(1) };
}

/** 规范化绝对/主目录路径并拦截越出 `/`、`~/` 或盘符根的 `..` 逃逸。 */
function normalizeAbsoluteFilePath(rawPath: string): string | null {
  const norm = stripWinExtendedPrefix(rawPath.replace(/\\/g, "/"));
  if (!isAbsoluteFilePath(norm)) return null;
  const { prefix, body } = splitAbsoluteBase(norm);
  const resolved = normalizeRelativePath(body ? body.split("/") : []);
  return resolved ? `${prefix}${resolved}` : null;
}

/** 将相对路径（允许 `../` 向上跳出，拒绝绝对路径与 Windows 盘符相对路径）基于宿主机绝对目录解析为规范化绝对路径。 */
export function resolveRelativeFromDir(relPath: string, absDir: string): string | null {
  const baseNorm = trimTrailingDirSlashes(absDir);
  const cleaned = relPath.replace(/\\/g, "/");
  if (
    !cleaned ||
    cleaned.startsWith("//") ||
    /^[a-zA-Z]:/.test(cleaned) ||
    isAbsoluteFilePath(cleaned) ||
    !baseNorm ||
    !isAbsoluteFilePath(baseNorm)
  ) {
    return null;
  }
  const { prefix, body } = splitAbsoluteBase(baseNorm);
  const baseParts = body ? body.split("/") : [];
  const resolved = normalizeRelativePath([...baseParts, ...cleaned.split("/")]);
  return resolved ? `${prefix}${resolved}` : null;
}

/** 解析已完成解码且已剥离查询/锚点的相对路径（不再二次拆 `[?#]`，保留字面 `#`/`?` 文件名）。 */
function resolveDecodedRelativePath(decodedPath: string, baseFilePath?: string): string | null {
  const cleaned = decodedPath.replace(/\\/g, "/");
  if (
    !cleaned ||
    cleaned.startsWith("//") ||
    /^[a-zA-Z]:/.test(cleaned) ||
    isAbsoluteFilePath(cleaned)
  ) {
    return null;
  }
  const baseNorm = baseFilePath?.replace(/\\/g, "/") ?? "";
  if (baseNorm && isAbsoluteFilePath(baseNorm)) {
    const { prefix, body } = splitAbsoluteBase(baseNorm);
    const dirParts = body.split("/").slice(0, -1);
    const resolved = normalizeRelativePath([...dirParts, ...cleaned.split("/")]);
    return resolved ? `${prefix}${resolved}` : null;
  }
  const baseParts = baseNorm ? baseNorm.split("/").slice(0, -1) : [];
  return normalizeRelativePath([...baseParts, ...cleaned.split("/")]);
}

/** URL 的查询和片段必须在解码前剥离，保留文件名中的字面 #、? 与 %；拦截编码伪造的 file:/ 等协议。 */
function decodeLocalPath(text: string): string | null {
  if (!text || CONTROL_CHAR_RE.test(text)) return null;
  let isFileUrl = false;
  if (/^file:/i.test(text)) {
    isFileUrl = true;
    let parsed: URL;
    try {
      parsed = new URL(text);
    } catch {
      return null;
    }
    const host = parsed.hostname.toLowerCase();
    if (host && host !== "localhost") return null;
    text = parsed.pathname;
  } else {
    const probe = safeDecode(text, 4);
    if (probe === null) return null;
    const trimmedProbe = probe.trim();
    if (
      /^file:/i.test(trimmedProbe) ||
      DANGEROUS_SCHEME_RE.test(trimmedProbe) ||
      (!BARE_FILE_LINE_RE.test(trimmedProbe) &&
        /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(trimmedProbe) &&
        !/^[a-zA-Z]:[\\/]/.test(trimmedProbe))
    ) {
      return null;
    }
  }

  const decodedPath = safeDecode(text);
  if (decodedPath === null) return null;
  let normalized = stripWinExtendedPrefix(decodedPath.replace(/\\/g, "/"));
  // 在 safeDecode 之后剥离 file:// 产生的 Windows 盘符前导 `/`（兼容 file:///C%3A/a.ts）。
  if (isFileUrl && /^\/[a-zA-Z]:\//.test(normalized)) {
    normalized = normalized.slice(1);
  }
  // 拦截协议相对路径 `//host/path`、Windows UNC `\\host\share` 与盘符相对路径 `C:foo.txt`。
  if (normalized.startsWith("//") || /^[a-zA-Z]:(?!\/)/.test(normalized)) return null;
  return normalized;
}

function splitUrlFragmentAndQuery(
  raw: string,
  allowBareLineHash = false,
): {
  path: string;
  line?: number;
  endLine?: number;
} {
  let text = raw;
  const isUrlLike = /^file:/i.test(text);
  let line: number | undefined;
  let endLine: number | undefined;

  const hashIdx = text.lastIndexOf("#");
  if (hashIdx >= 0) {
    const frag = text.slice(hashIdx + 1);
    const lineMatch = LINE_FRAG_RE.exec(frag.trim());
    if (lineMatch) {
      text = text.slice(0, hashIdx);
      const start = Number(lineMatch[1]);
      if (Number.isFinite(start) && start > 0) {
        line = start;
        if (lineMatch[2]) {
          const end = Number(lineMatch[2]);
          if (Number.isFinite(end) && end >= start) endLine = end;
        }
      }
    } else if (isUrlLike) {
      text = text.slice(0, hashIdx);
    } else if (allowBareLineHash) {
      // 仅剥离位于 `:L?\d+...` 行号后缀之后的 `#片段`，保留 `C#.cs:10` / `src/foo#bar.ts:12` 等文件名内的 `#`。
      const bareHashMatch = BARE_FILE_LINE_HASH_RE.exec(text);
      if (bareHashMatch?.[1]) text = bareHashMatch[1];
    }
  }

  const queryIdx = text.indexOf("?");
  if (queryIdx >= 0) {
    const query = text.slice(queryIdx + 1);
    if (isUrlLike || QUERY_PARAM_RE.test(query)) {
      text = text.slice(0, queryIdx);
    }
  }
  return { path: text, line, endLine };
}

export function resolveWorkspaceImageRef(src: string, baseFilePath?: string): string | null {
  const path = decodeLocalPath(splitUrlFragmentAndQuery(src).path);
  if (!path) return null;
  return isAbsoluteFilePath(path)
    ? normalizeAbsoluteFilePath(path)
    : resolveDecodedRelativePath(path, baseFilePath);
}

/** 解析并打开 HTML 沙箱预览内的安全相对本地链接（严禁协议、绝对路径、协议相对路径与越界穿越）。 */
export function openHtmlPreviewLocalLink(
  sessionId: string,
  rawHref: string,
  baseFilePath: string,
): boolean {
  const href = rawHref.trim();
  if (
    !href ||
    CONTROL_CHAR_RE.test(href) ||
    href.startsWith("#") ||
    /^(?:[a-zA-Z][a-zA-Z0-9+.-]*:|[/\\~])/.test(href)
  ) {
    return false;
  }
  const stripped = href.split(/[?#]/)[0] ?? "";
  if (!stripped) return false;
  const decoded = safeDecode(stripped, 4);
  if (!decoded) return false;
  const rawNormalized = decoded.replace(/\\/g, "/");
  const normalized = rawNormalized.trim();
  if (
    !normalized ||
    CONTROL_CHAR_RE.test(rawNormalized) ||
    normalized.startsWith("#") ||
    normalized.startsWith("//") ||
    /^(?:[a-zA-Z][a-zA-Z0-9+.-]*:|[/\\~])/.test(normalized) ||
    isAbsoluteFilePath(normalized) ||
    /^[a-zA-Z]:/.test(normalized)
  ) {
    return false;
  }
  // 项目外单文件预览仅放行同目录及子目录相对跳转，禁止经 `..` 漫游宿主机任意上级目录。
  if (isAbsoluteFilePath(baseFilePath) && !normalizeRelativePath(normalized.split("/"))) {
    return false;
  }
  const resolved = resolveDecodedRelativePath(normalized, baseFilePath);
  if (!resolved) return false;
  openWorkspaceFile(sessionId, resolved);
  return true;
}

function parseFileTarget(rawHref: string): {
  path: string;
  line?: number;
  endLine?: number;
} {
  const split = splitUrlFragmentAndQuery(rawHref, BARE_FILE_LINE_HASH_RE.test(rawHref));
  let text = split.path;
  let { line, endLine } = split;

  const decodedPath = decodeLocalPath(text);
  if (!decodedPath) return { path: "", line, endLine };
  text = decodedPath;

  // 支持 `foo.rs:120`、`foo.rs:120:4`、`foo.rs:10-20`、`foo.rs:10:5-20` 或 `foo.rs:10:5-20:8` 行号后缀（跳过 Windows 盘符 `C:/`）。
  if (line === undefined) {
    const colonMatch = /^(.*?[^/]):L?(\d+)(?::(\d+))?(?:-L?(\d+)(?::(\d+))?)?$/i.exec(text);
    if (colonMatch?.[1] && colonMatch[2]) {
      const parsed = Number(colonMatch[2]);
      if (Number.isFinite(parsed) && parsed > 0) {
        text = colonMatch[1];
        line = parsed;
        if (colonMatch[4]) {
          const parsedEnd = Number(colonMatch[4]);
          if (Number.isFinite(parsedEnd) && parsedEnd >= parsed) endLine = parsedEnd;
        }
      }
    }
  }

  return { path: text, line, endLine };
}

/** 统一处理对话或 Markdown 文件预览中的任意链接点击。 */
export function handleMarkdownLink(sessionId: string, rawHref: string, baseFilePath?: string) {
  const href = rawHref.trim();
  if (
    !href ||
    CONTROL_CHAR_RE.test(href) ||
    BIDI_CHAR_RE.test(href) ||
    DANGEROUS_SCHEME_RE.test(href) ||
    (/^(?:\/\/|\\\\)/.test(href) && !/^\\\\\?\\[a-zA-Z]:\\/.test(href))
  )
    return;

  // 解码后复检全部协议与 BiDi 控制符，防止 javascript%3a / file%3a/// / ftp%3a// 落入本地文件分支。
  const preDecoded = safeDecode(href, 4);
  if (preDecoded === null) return;
  const decodedTrim = preDecoded.trim();
  if (DANGEROUS_SCHEME_RE.test(decodedTrim)) return;
  if (/^file:/i.test(decodedTrim) && !/^file:/i.test(href)) return;
  if (/^https?:/i.test(decodedTrim) && !/^https?:\/\//i.test(href)) return;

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

  if (EXTERNAL_NON_WEB_SCHEME_RE.test(decodedTrim)) {
    copyText(href, "已复制链接");
    return;
  }

  // 显式拒绝 Windows 盘符相对路径（如 `C:foo.rs`），不误当未知协议复制。
  if (/^[a-zA-Z]:(?:[^\\/]|$)/.test(decodedTrim)) {
    toast("文件路径无效", "alert", "", "error");
    return;
  }

  // 其余未知协议（含编码协议）不按文件路径误解析，但允许 `README.md:42`、`src\main.rs:42`、`Makefile:42` 这类文件行号写法。
  const looksLikeFileLine = BARE_FILE_LINE_RE.test(href);
  if (
    !looksLikeFileLine &&
    /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(decodedTrim) &&
    !/^file:/i.test(decodedTrim) &&
    !/^[a-zA-Z]:[\\/]/.test(decodedTrim)
  ) {
    copyText(href, "已复制链接");
    return;
  }

  const target = parseFileTarget(href);
  if (!target.path) return;

  const session = useMesh.getState().sessions.find((s) => s.id === sessionId);
  const cwd = session?.cwd ? trimTrailingDirSlashes(session.cwd) : "";
  const cwdPrefix = cwd ? (cwd.endsWith("/") ? cwd : `${cwd}/`) : "";
  const isAbs = isAbsoluteFilePath(target.path);

  if (isAbs) {
    const normalizedAbs = normalizeAbsoluteFilePath(target.path);
    if (!normalizedAbs) {
      toast("文件路径无效", "alert", "", "error");
      return;
    }
    const stripCwdPrefix = (abs: string, prefix: string): string | null => {
      if (!prefix) return null;
      if (abs.startsWith(prefix)) return abs.slice(prefix.length);
      if (
        /^[a-zA-Z]:\//.test(abs) &&
        /^[a-zA-Z]:\//.test(prefix) &&
        abs.toLowerCase().startsWith(prefix.toLowerCase())
      ) {
        return abs.slice(prefix.length);
      }
      return null;
    };
    const tail = stripCwdPrefix(normalizedAbs, cwdPrefix);
    if (tail !== null) {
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
    openWorkspaceFile(sessionId, normalizedAbs, target.line, target.endLine);
    return;
  }

  const hasAbsBase = Boolean(baseFilePath && isAbsoluteFilePath(baseFilePath));
  const resolved = resolveDecodedRelativePath(target.path, baseFilePath);
  if (resolved) {
    // 含项目会话与无项目沙箱会话均由 Hub `session_working_dir` 统一解析工作区相对路径。
    openWorkspaceFile(sessionId, resolved, target.line, target.endLine);
    return;
  }
  // 相对路径含 `../` 跳出当前项目根时，仅对项目内相对基路径基于 cwd 还原；绝对基路径越界绝不回退 cwd。
  const baseDir = hasAbsBase
    ? ""
    : baseFilePath && cwd
      ? trimTrailingDirSlashes(
          `${cwdPrefix}${baseFilePath.replace(/\\/g, "/").split("/").slice(0, -1).join("/")}`,
        )
      : cwd;
  const externalAbs = baseDir ? resolveRelativeFromDir(target.path, baseDir) : null;
  if (externalAbs) {
    openWorkspaceFile(sessionId, externalAbs, target.line, target.endLine);
    return;
  }
  toast("文件路径无效", "alert", "", "error");
}
