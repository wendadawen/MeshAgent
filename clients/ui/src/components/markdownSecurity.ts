// Markdown 安全校验与 AST 加固：链接/图片协议白名单、多重解码、BiDi/控制字符拦截、本地路径识别与消息级 DOM ID 隔离。

import { defaultUrlTransform } from "react-markdown";
import { parseSafeHttpUrl } from "../lib/format";
import type { HastNode } from "./MarkdownCodeBlock";

// 完整路径（含 `/`）或附带显式行号时允许的工作区文件扩展名。
const PATH_FILE_EXT_RE =
  /\.(?:tsx?|jsx?|mjs|cjs|mts|cts|rs|zig|py[iwx]?|pxd|bzl|bazel|go|java|kt|kts|scala|groovy|dart|swift|rb|php|lua|pl|pm|jl|ex|exs|erl|hs|ml|mli|clj|c|cc|cpp|cxx|h|hh|hpp|hxx|ipp|tpp|inl|ixx|cppm|xpu|xh|cu|cuh|hip|cl|metal|sycl|mm|m|cs|css|scss|less|html?|xhtml|vue|svelte|astro|json[c5l]?|ndjson|toml|ya?ml|mdx?|tex|sh|bash|zsh|fish|ps1|bat|cmd|sql|xml|svg|plist|csv|tsv|pdf|txt|lock|proto|thrift|graphql|gql|cmake|mk|mak|ninja|gradle|ini|cfg|conf|properties|env|nix|vim|glsl|vert|frag|comp|hlsl|wgsl|ll|mlir|td|ptx|asm|s|v|sv|svh|vhd|vhdl|dockerfile|makefile|diff|patch)$/i;
// 无 `/` 且无行号时的安全扩展名：排除易与对象属性/方法/ccTLD 域名冲突的短后缀。
const BARE_SAFE_EXT_RE =
  /\.(?:tsx|jsx|mjs|cjs|java|kt|kts|swift|cpp|hpp|scss|less|vue|svelte|jsonc|toml|ya?ml|mdx?|bash|zsh|sql|xml|svg|csv|tsv|pdf|txt|proto|gradle|dockerfile|makefile)$/i;
const BARE_COMPOUND_EXT_RE =
  /\.(?:config|conf|module|test|spec|d)\.(?:tsx?|jsx?|mjs|cjs|css|scss|json)$/i;
const BARE_KNOWN_NAME_SRC =
  "Makefile|Dockerfile|LICENSE|Containerfile|Justfile|Gemfile|Rakefile|Procfile|Vagrantfile";
const BARE_KNOWN_NAMES = new Set(BARE_KNOWN_NAME_SRC.split("|"));
const BARE_ROOT_MANIFESTS = new Set(
  "package.json package-lock.json tsconfig.json Cargo.lock yarn.lock poetry.lock uv.lock Gemfile.lock flake.lock composer.json deno.json biome.json turbo.json vercel.json tauri.conf.json index.html".split(
    " ",
  ),
);
const COLON_LINE_SRC = ":L?\\d+(?::\\d+)?(?:-L?\\d+(?::\\d+)?)?";
const LINE_SUFFIX_RE = new RegExp(`(?:${COLON_LINE_SRC}|#L?\\d+(?:-L?\\d+)?)$`, "i");

function hasValidFileStem(seg: string): boolean {
  const dot = seg.lastIndexOf(".");
  if (dot <= 0) return false;
  return /[\p{L}\p{N}_]/u.test(seg.slice(0, dot));
}

// 与 lib/format.ts 中 UNSAFE_URL_CHAR_RE 保持字符集一致。
const HAS_CONTROL_OR_BIDI_RE =
  /[\u0000-\u001f\u007f-\u009f\u00ad\u061c\u200b-\u200f\u2028-\u202e\u2060\u2066-\u2069\ufeff]/;
const CONTROL_CHAR_RE = new RegExp(HAS_CONTROL_OR_BIDI_RE.source, "g");

/** 识别行内反引号中的工作区文件路径（可选行号/范围），拦截命令行、版本号、零宽与 BiDi 控制符。 */
export function looksLikeWorkspaceFileRef(raw: string): boolean {
  const text = raw.trim();
  if (text.length < 3 || text.length > 260) return false;
  if (HAS_CONTROL_OR_BIDI_RE.test(text) || /[\s<>|`"'?*\\()[\]{};,=@]/.test(text)) {
    return false;
  }
  if (/^(?:https?:|mailto:|tel:|javascript:|vbscript:|data:|blob:|[-$@#~])/.test(text)) {
    return false;
  }
  if (text.includes("://") || text.includes("..") || text.includes("//")) return false;
  const base = text.replace(LINE_SUFFIX_RE, "");
  const hasLineSuffix = base !== text;
  if (!base || base.endsWith("/") || base.includes("#") || /^v?\d+(?:\.\d+)+$/i.test(base)) {
    return false;
  }
  const colonChecked = /^[a-zA-Z]:\//.test(base) ? base.slice(2) : base;
  if (colonChecked.includes(":")) return false;

  if (base.includes("/")) {
    const seg = base.split("/").pop() ?? "";
    if (!seg || seg === ".") return false;
    return BARE_KNOWN_NAMES.has(seg) || (hasValidFileStem(seg) && PATH_FILE_EXT_RE.test(seg));
  }

  if (BARE_KNOWN_NAMES.has(base) || BARE_ROOT_MANIFESTS.has(base)) return true;
  if (!hasValidFileStem(base)) return false;
  if (hasLineSuffix) return PATH_FILE_EXT_RE.test(base);
  return BARE_SAFE_EXT_RE.test(base) || BARE_COMPOUND_EXT_RE.test(base);
}

export const UNSAFE_HREF_RE = /^(javascript|vbscript|data|blob):/i;
const MAIL_TEL_SCHEME_RE = /^(?:mailto:|tel:)/i;
export const SAFE_DATA_IMAGE_RE =
  /^data:image\/(?:png|jpe?g|gif|webp|avif|bmp|x-icon|vnd\.microsoft\.icon)(?:;[a-z0-9=+-]+)*,/i;
const SAFE_SVG_BASE64_DATA_IMAGE_RE =
  /^data:image\/svg\+xml(?:;charset=(?:utf-8|us-ascii))?;base64,[A-Za-z0-9+/=]{4,}$/i;
export const LOCAL_FILE_URI_RE = /^file:\/\/(?!mesh-data-img\/|mesh-local\/)(?:localhost)?\//i;
const HAS_SCHEME_RE = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;
export const PROTOCOL_RELATIVE_RE = /^[/\\]{2}/;
const LOCAL_HREF_PREFIX = "file://mesh-local/";
export const LOCAL_HREF_PREFIX_RE = /^file:\/\/mesh-local\//i;
const LOCAL_DATA_IMG_PREFIX = "file://mesh-data-img/";
export const LOCAL_DATA_IMG_PREFIX_RE = /^file:\/\/mesh-data-img\//i;
const ENCODED_WIN_DRIVE_RE = /^[a-zA-Z]:(?:%5[cC]|%2[fF]|[\\/])/;
const WINDOWS_PATH_RE = /^[a-zA-Z]:[\\/][^<>|"'?*]+$/;
const BARE_FILE_HREF_RE = new RegExp(
  `^(?:[^:/\\\\<>|"'?*]+\\\\)*(?:${BARE_KNOWN_NAME_SRC}|[^:/\\\\<>|"'?*]*[\\p{L}\\p{N}_+]\\.[A-Za-z0-9]{1,12})${COLON_LINE_SRC}$`,
  "iu",
);

export const stripControlAndTrim = (value: string) => value.replace(CONTROL_CHAR_RE, "").trim();

/** 迭代解码 URL（最多 3 层）并按 fail-closed 处理非法百分号序列、控制字符与 BiDi 覆写符。 */
function safeDecodeHref(value: string): string | null {
  if (!value.includes("%")) return HAS_CONTROL_OR_BIDI_RE.test(value) ? null : value;
  let cur = value;
  for (let pass = 0; pass < 3 && cur.includes("%"); pass += 1) {
    try {
      const next = decodeURIComponent(cur);
      if (HAS_CONTROL_OR_BIDI_RE.test(next)) return null;
      if (next === cur) break;
      cur = next;
    } catch {
      return null;
    }
  }
  return HAS_CONTROL_OR_BIDI_RE.test(cur) ? null : cur;
}

function isProtectedLocalHref(value: string): boolean {
  if (!value || UNSAFE_HREF_RE.test(value) || MAIL_TEL_SCHEME_RE.test(value)) return false;
  if (/^https?:/i.test(value)) return false;
  const d = safeDecodeHref(value);
  return Boolean(
    d &&
    !PROTOCOL_RELATIVE_RE.test(d) &&
    !UNSAFE_HREF_RE.test(d) &&
    !MAIL_TEL_SCHEME_RE.test(d) &&
    !/^https?:/i.test(d) &&
    (WINDOWS_PATH_RE.test(d) || BARE_FILE_HREF_RE.test(d)),
  );
}

export function unwrapProtectedLocal(raw: string): string | null {
  const local = stripControlAndTrim(raw.replace(LOCAL_HREF_PREFIX_RE, ""));
  if (!isProtectedLocalHref(local)) return null;
  if (ENCODED_WIN_DRIVE_RE.test(local) || /%5[cC]/.test(local)) {
    return safeDecodeHref(local) ?? local;
  }
  return local;
}

const ASCII_EDGE_WS_RE = /^[ \t\n\r\f]+|[ \t\n\r\f]+$/g;
const trimEdgeAsciiWs = (value: string) => value.replace(ASCII_EDGE_WS_RE, "");

/** 校验并还原安全链接目标：仅剥离首尾 ASCII 空白后拦截控制/BiDi 字符、伪协议、畸形 HTTP 与内嵌凭证。 */
export function resolveSafeHref(rawHref: string | undefined): string | null {
  if (!rawHref) return null;
  const raw = trimEdgeAsciiWs(rawHref);
  if (!raw || HAS_CONTROL_OR_BIDI_RE.test(raw)) return null;
  if (LOCAL_HREF_PREFIX_RE.test(raw)) return unwrapProtectedLocal(raw);
  const decoded = safeDecodeHref(raw);
  if (
    !decoded ||
    UNSAFE_HREF_RE.test(raw) ||
    UNSAFE_HREF_RE.test(decoded) ||
    PROTOCOL_RELATIVE_RE.test(raw) ||
    PROTOCOL_RELATIVE_RE.test(decoded)
  ) {
    return null;
  }
  if (/^https?:/i.test(raw) || /^https?:/i.test(decoded)) {
    if (!/^https?:\/\//i.test(raw)) return null;
    const parsed = parseSafeHttpUrl(raw);
    return parsed ? raw : null;
  }
  if (LOCAL_DATA_IMG_PREFIX_RE.test(raw)) return null;
  if (MAIL_TEL_SCHEME_RE.test(raw) || LOCAL_FILE_URI_RE.test(raw)) return raw;
  if (isProtectedLocalHref(raw)) {
    return ENCODED_WIN_DRIVE_RE.test(raw) || /%5[cC]/.test(raw) ? decoded : raw;
  }
  return HAS_SCHEME_RE.test(raw) || HAS_SCHEME_RE.test(decoded) ? null : raw;
}

/** 严格校验图片最终 src：正文仅放行 HTTP(S) 或栅格 data URL；受控本地解析额外允许 base64 SVG。 */
export function isSafeImageUrl(
  rawUrl: string | null | undefined,
  options?: { allowBase64Svg?: boolean },
): string | null {
  if (!rawUrl) return null;
  const cleaned = trimEdgeAsciiWs(rawUrl);
  if (!cleaned || HAS_CONTROL_OR_BIDI_RE.test(cleaned)) return null;
  if (!cleaned || UNSAFE_HREF_RE.test(cleaned)) {
    if (cleaned && SAFE_DATA_IMAGE_RE.test(cleaned)) return cleaned;
    if (cleaned && options?.allowBase64Svg && SAFE_SVG_BASE64_DATA_IMAGE_RE.test(cleaned)) {
      return cleaned;
    }
    return null;
  }
  if (PROTOCOL_RELATIVE_RE.test(cleaned)) return null;
  if (/^https?:/i.test(cleaned)) {
    return /^https?:\/\//i.test(cleaned) && parseSafeHttpUrl(cleaned) ? cleaned : null;
  }
  if (SAFE_DATA_IMAGE_RE.test(cleaned)) return cleaned;
  return options?.allowBase64Svg && SAFE_SVG_BASE64_DATA_IMAGE_RE.test(cleaned) ? cleaned : null;
}

/** 在 rehypeSanitize 之前临时保护本地路径与安全栅格 data:image/，避免被误判为未知协议剥离。 */
export function rehypeProtectLocalLinks() {
  const visit = (node: HastNode) => {
    if (node.type === "element" && (node.tagName === "a" || node.tagName === "img")) {
      const attr = node.tagName === "a" ? "href" : "src";
      const val = node.properties?.[attr];
      if (typeof val === "string") {
        // 含控制/零宽/BiDi 字符时严禁剥离后包装放行，原样保留交由下游 fail-closed 拒收。
        const trimmed = trimEdgeAsciiWs(val);
        if (trimmed && !HAS_CONTROL_OR_BIDI_RE.test(trimmed)) {
          const prefix =
            node.tagName === "img" && SAFE_DATA_IMAGE_RE.test(trimmed)
              ? LOCAL_DATA_IMG_PREFIX
              : isProtectedLocalHref(trimmed)
                ? LOCAL_HREF_PREFIX
                : "";
          if (prefix) node.properties = { ...node.properties, [attr]: `${prefix}${trimmed}` };
        }
      }
    }
    node.children?.forEach(visit);
  };
  return (tree: HastNode) => visit(tree);
}

/** 为消息内脚注与原始 HTML id 及对应 `#fragment` 引用添加消息唯一前缀，避免多消息 DOM id 冲突。 */
export function rehypePrefixIds(prefix: string) {
  const visit = (node: HastNode) => {
    if (node.type === "element" && node.properties) {
      const props = node.properties as Record<string, unknown>;
      if (typeof props.id === "string" && props.id && !props.id.startsWith(`${prefix}-`)) {
        props.id = `${prefix}-${props.id}`;
      }
      if (typeof props.href === "string" && props.href.startsWith("#") && props.href.length > 1) {
        const frag = props.href.slice(1);
        if (!frag.startsWith(`${prefix}-`)) props.href = `#${prefix}-${frag}`;
      }
      for (const attr of ["ariaDescribedBy", "ariaLabelledBy"] as const) {
        const val = props[attr];
        if (Array.isArray(val)) {
          props[attr] = val.map((item) =>
            typeof item === "string" && item && !item.startsWith(`${prefix}-`)
              ? `${prefix}-${item}`
              : item,
          );
        } else if (typeof val === "string" && val.trim()) {
          props[attr] = val
            .trim()
            .split(/\s+/)
            .map((item) => (item.startsWith(`${prefix}-`) ? item : `${prefix}-${item}`))
            .join(" ");
        }
      }
    }
    node.children?.forEach(visit);
  };
  return (tree: HastNode) => visit(tree);
}

/** 覆盖 react-markdown 默认 URL 清洗：保留本地文件链接与图片安全 data:image/，同时阻断反斜杠协议相对 URL 与危险协议。 */
export function safeUrlTransform(url: string, key?: string): string {
  const cleaned = trimEdgeAsciiWs(url);
  if (!cleaned || HAS_CONTROL_OR_BIDI_RE.test(cleaned)) return "";
  const decoded = cleaned ? safeDecodeHref(cleaned) : null;
  if (!cleaned || !decoded || PROTOCOL_RELATIVE_RE.test(rawOrDecoded(cleaned, decoded))) return "";
  if (key === "src") {
    if (LOCAL_DATA_IMG_PREFIX_RE.test(cleaned)) {
      const dataUrl = stripControlAndTrim(cleaned.replace(LOCAL_DATA_IMG_PREFIX_RE, ""));
      return SAFE_DATA_IMAGE_RE.test(dataUrl) ? dataUrl : "";
    }
    if (SAFE_DATA_IMAGE_RE.test(cleaned)) return cleaned;
  }
  if (UNSAFE_HREF_RE.test(cleaned) || UNSAFE_HREF_RE.test(decoded)) return "";
  if (LOCAL_HREF_PREFIX_RE.test(cleaned)) {
    const local = stripControlAndTrim(cleaned.replace(LOCAL_HREF_PREFIX_RE, ""));
    return isProtectedLocalHref(local) ? `${LOCAL_HREF_PREFIX}${local}` : "";
  }
  if (/^https?:/i.test(cleaned) || /^https?:/i.test(decoded)) {
    return /^https?:\/\//i.test(cleaned) && parseSafeHttpUrl(cleaned) ? cleaned : "";
  }
  if (LOCAL_DATA_IMG_PREFIX_RE.test(cleaned)) return "";
  if (LOCAL_FILE_URI_RE.test(cleaned) || isProtectedLocalHref(cleaned) || /^tel:/i.test(cleaned)) {
    return cleaned;
  }
  return defaultUrlTransform(cleaned);
}

function rawOrDecoded(raw: string, decoded: string): string {
  return PROTOCOL_RELATIVE_RE.test(raw) ? raw : decoded;
}
