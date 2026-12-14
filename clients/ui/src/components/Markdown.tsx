// Markdown 正文：面向 AI 工程输出的完整富文本管线（GFM 宽表、LaTeX 公式、Mermaid 图表、受控折叠块与代码高亮）。

import "katex/dist/katex.min.css";
import {
  createContext,
  memo,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import ReactMarkdown, { defaultUrlTransform, type Components, type Options } from "react-markdown";
import rehypeHighlight from "rehype-highlight";
import rehypeKatex from "rehype-katex";
import rehypeRaw from "rehype-raw";
import rehypeSanitize, { defaultSchema } from "rehype-sanitize";
import remarkGfm from "remark-gfm";
import remarkMath from "remark-math";
import { Icon } from "./Icon";
import { MermaidBlock, useCopyFeedback } from "./MermaidBlock";
import { remarkCjkEmphasis } from "./remarkCjkEmphasis";
import { matchFenceOpen, normalizeMathDelimiters, remarkSafeMath } from "./remarkSafeMath";
import styles from "./Markdown.module.css";

interface HastNode {
  type: string;
  value?: string;
  tagName?: string;
  properties?: { className?: unknown; href?: unknown };
  children?: HastNode[];
}

interface MarkdownRuntime {
  streaming: boolean;
  onOpenLink?: (url: string) => void;
  onResolveImage?: (src: string) => Promise<string | null>;
  onCopy?: (text: string) => Promise<boolean>;
}

const MarkdownCtx = createContext<MarkdownRuntime>({ streaming: false });
const InPreCtx = createContext(false);
const InLinkCtx = createContext(false);

// 完整路径（含 `/`）或附带显式行号时允许的工作区文件扩展名。
const PATH_FILE_EXT_RE =
  /\.(?:tsx?|jsx?|mjs|cjs|rs|py|go|java|kt|kts|swift|c|cc|cpp|h|hpp|css|scss|less|html?|vue|svelte|jsonc?|toml|ya?ml|mdx?|sh|bash|zsh|sql|xml|svg|csv|tsv|pdf|txt|lock|proto|gradle|ini|cfg|conf|env|dockerfile|makefile)$/i;
// 无 `/` 且无行号时的安全扩展名：排除易与对象属性/方法/ccTLD 域名冲突的短后缀（.env/.json/.go/.lock/.h/.c/.rs/.sh/.ts/.js/.py 等）。
const BARE_SAFE_EXT_RE =
  /\.(?:tsx|jsx|mjs|cjs|java|kt|kts|swift|cpp|hpp|scss|less|vue|svelte|jsonc|toml|ya?ml|mdx?|bash|zsh|sql|xml|svg|csv|tsv|pdf|txt|proto|gradle|dockerfile|makefile)$/i;
// 复合工程后缀（如 `vite.config.ts`、`FilesTab.module.css`、`index.d.ts`），与对象属性链天然无交集。
const BARE_COMPOUND_EXT_RE =
  /\.(?:config|conf|module|test|spec|d)\.(?:tsx?|jsx?|mjs|cjs|css|scss|json)$/i;
// 无扩展名工作区常见根文件白名单（已剔除被扩展名规则覆盖的冗余项）。
const BARE_KNOWN_NAMES = new Set(["Makefile", "Dockerfile", "LICENSE"]);
// 使用歧义后缀（`.json`/`.lock`/`.html`）但高置信度属于项目根目录清单的文件名。
const BARE_ROOT_MANIFESTS = new Set([
  "package.json",
  "package-lock.json",
  "tsconfig.json",
  "Cargo.lock",
  "yarn.lock",
  "poetry.lock",
  "uv.lock",
  "Gemfile.lock",
  "flake.lock",
  "composer.json",
  "deno.json",
  "biome.json",
  "turbo.json",
  "vercel.json",
  "tauri.conf.json",
  "index.html",
]);
const COLON_LINE_SRC = ":L?\\d+(?::\\d+|-L?\\d+)?";
const LINE_SUFFIX_RE = new RegExp(`(?:${COLON_LINE_SRC}|#L?\\d+(?:-L?\\d+)?)$`, "i");

function hasValidFileStem(seg: string): boolean {
  const dot = seg.lastIndexOf(".");
  if (dot <= 0) return false;
  return /[\p{L}\p{N}_]/u.test(seg.slice(0, dot));
}

/** 识别行内反引号中的工作区文件路径（可选行号/范围），严格排除命令行、版本号、纯后缀、对象属性与常见域名。 */
export function looksLikeWorkspaceFileRef(raw: string): boolean {
  const text = raw.trim();
  if (text.length < 3 || text.length > 260) return false;
  if (/[\s\u0000-\u001f\u007f<>|`"'?*\\()[\]{};,=@]/.test(text)) return false;
  if (/^(?:https?:|mailto:|tel:|javascript:|vbscript:|data:|blob:|[-$@#~])/.test(text)) {
    return false;
  }
  if (text.includes("://") || text.includes("..") || text.includes("//")) return false;
  const base = text.replace(LINE_SUFFIX_RE, "");
  const hasLineSuffix = base !== text;
  if (!base || base.endsWith("/") || base.includes("#") || /^v?\d+(?:\.\d+)+$/i.test(base)) {
    return false;
  }
  // 仅允许 Windows 盘符（`C:/...`）与末尾行号处存在 `:`，拒绝 `std::fs` / `foo:bar.ts` / 多段冒号。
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

function textOf(node: HastNode | undefined): string {
  if (!node) return "";
  if (node.type === "text") return node.value ?? "";
  return (node.children ?? []).map(textOf).join("");
}

function langOf(node: HastNode | undefined): string {
  const code = node?.children?.find((c) => c.tagName === "code");
  const classes = Array.isArray(code?.properties?.className) ? code.properties.className : [];
  const lang = classes.find((c): c is string => typeof c === "string" && c.startsWith("language-"));
  return lang ? lang.slice("language-".length) : "text";
}

function CodeBlock(props: { node?: HastNode; children?: ReactNode }) {
  const { streaming, onCopy } = useContext(MarkdownCtx);
  const { copied, copy } = useCopyFeedback(onCopy);

  const lang = langOf(props.node);

  if (lang.toLowerCase() === "mermaid") {
    const raw = textOf(props.node).replace(/\n$/, "");
    return <MermaidBlock code={raw} streaming={streaming} onCopy={onCopy} />;
  }

  // 仅在点击复制时遍历 AST 提取代码原文，避免每次渲染重复遍历高亮节点。
  const onClickCopy = () => copy(textOf(props.node).replace(/\n$/, ""));
  return (
    <div className={styles.cb}>
      <div className={styles.cbHead}>
        <span className={styles.cbLang}>{lang}</span>
        <button
          type="button"
          className={copied ? `${styles.cbCopy} ${styles.cbDone}` : styles.cbCopy}
          onClick={onClickCopy}
        >
          <Icon name={copied ? "check" : "copy"} size={13} />
          {copied ? "已复制" : "复制"}
        </button>
      </div>
      <pre className={styles.pre}>
        <InPreCtx.Provider value={true}>{props.children}</InPreCtx.Provider>
      </pre>
    </div>
  );
}

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/g;
const UNSAFE_HREF_RE = /^(javascript|vbscript|data|blob):/i;
const SAFE_EXTERNAL_SCHEME_RE = /^(https?:|mailto:|tel:)/i;
const LOCAL_FILE_URI_RE = /^file:\/\/(?:localhost)?\//i;
const HAS_SCHEME_RE = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;
const LOCAL_HREF_PREFIX = "file://mesh-local/";
const LOCAL_HREF_PREFIX_RE = /^file:\/\/mesh-local\//i;
const LOCAL_HREF_RE = new RegExp(`^(?:[a-zA-Z]:[\\\\/]|[^:/?#]+${COLON_LINE_SRC}$)`, "i");

function stripControlAndTrim(value: string): string {
  return value.replace(CONTROL_CHAR_RE, "").trim();
}

function isProtectedLocalHref(value: string): boolean {
  return (
    Boolean(value) &&
    !UNSAFE_HREF_RE.test(value) &&
    !SAFE_EXTERNAL_SCHEME_RE.test(value) &&
    LOCAL_HREF_RE.test(value)
  );
}

/** 校验并还原安全链接目标：受保护本地前缀必须严格符合本地路径格式，其余外链仅放行白名单协议或无协议相对路径。 */
export function resolveSafeHref(rawHref: string | undefined): string | null {
  if (!rawHref) return null;
  const raw = stripControlAndTrim(rawHref);
  if (!raw) return null;
  if (LOCAL_HREF_PREFIX_RE.test(raw)) {
    const local = stripControlAndTrim(raw.replace(LOCAL_HREF_PREFIX_RE, ""));
    return isProtectedLocalHref(local) ? local : null;
  }
  if (UNSAFE_HREF_RE.test(raw)) return null;
  if (SAFE_EXTERNAL_SCHEME_RE.test(raw)) return raw;
  if (LOCAL_HREF_RE.test(raw) || LOCAL_FILE_URI_RE.test(raw)) return raw;
  if (!HAS_SCHEME_RE.test(raw) && !raw.startsWith("//")) return raw;
  return null;
}

/** 在 rehypeSanitize 之前为 `file.rs:120` 与 `C:/...` 本地路径临时加上合法 `file:` 前缀，避免被误判为未知协议剥离。 */
function rehypeProtectLocalLinks() {
  return (tree: HastNode) => {
    const visit = (node: HastNode) => {
      if (node.type === "element" && node.tagName === "a") {
        const href = node.properties?.href;
        if (typeof href === "string") {
          const trimmed = stripControlAndTrim(href);
          if (isProtectedLocalHref(trimmed)) {
            node.properties = { ...node.properties, href: `${LOCAL_HREF_PREFIX}${trimmed}` };
          }
        }
      }
      if (Array.isArray(node.children)) {
        for (const child of node.children) visit(child);
      }
    };
    visit(tree);
  };
}

/** 覆盖 react-markdown 默认 URL 清洗：保留 `file://` 本地文件链接与 `file.py:120` 行号链接，同时阻断绕过与危险协议。 */
function safeUrlTransform(url: string): string {
  const cleaned = stripControlAndTrim(url);
  if (!cleaned || UNSAFE_HREF_RE.test(cleaned)) return "";
  if (LOCAL_HREF_PREFIX_RE.test(cleaned)) {
    const local = stripControlAndTrim(cleaned.replace(LOCAL_HREF_PREFIX_RE, ""));
    return isProtectedLocalHref(local) ? `${LOCAL_HREF_PREFIX}${local}` : "";
  }
  if (LOCAL_FILE_URI_RE.test(cleaned) || isProtectedLocalHref(cleaned)) {
    return cleaned;
  }
  return defaultUrlTransform(cleaned);
}

function SafeLink(props: { href?: string; children?: ReactNode }) {
  const { onOpenLink } = useContext(MarkdownCtx);
  const clean = resolveSafeHref(props.href);
  const isSafe = clean !== null;
  const isHttp = Boolean(clean && /^https?:\/\//i.test(clean));
  return (
    <a
      href={clean ?? undefined}
      title={clean ?? undefined}
      target={isHttp && !onOpenLink ? "_blank" : undefined}
      rel={isHttp && !onOpenLink ? "noreferrer" : undefined}
      onClick={(e) => {
        if (!isSafe) {
          e.preventDefault();
          return;
        }
        if (onOpenLink) {
          e.preventDefault();
          onOpenLink(clean);
        }
      }}
    >
      <InLinkCtx.Provider value={true}>{props.children}</InLinkCtx.Provider>
    </a>
  );
}

function SafeImage(props: { src?: string; alt?: string }) {
  const { onResolveImage } = useContext(MarkdownCtx);
  const raw = props.src?.trim() ?? "";
  const isDirect = /^(https?:|data:image\/)/i.test(raw);
  const [resolved, setResolved] = useState<string | null>(isDirect ? raw : null);

  useEffect(() => {
    if (isDirect) {
      setResolved(raw);
      return;
    }
    setResolved(null);
    if (!raw || !onResolveImage || UNSAFE_HREF_RE.test(raw)) return;
    let alive = true;
    void onResolveImage(raw).then((url) => {
      if (alive) setResolved(url);
    });
    return () => {
      alive = false;
    };
  }, [raw, isDirect, onResolveImage]);

  if (!resolved) return null;
  const remote = /^https?:/i.test(resolved);
  return (
    <img
      src={resolved}
      alt={props.alt ?? ""}
      loading="lazy"
      {...(remote ? { referrerPolicy: "no-referrer" as const } : {})}
    />
  );
}

function InlineCode(props: { className?: string; children?: ReactNode }) {
  const inPre = useContext(InPreCtx);
  const inLink = useContext(InLinkCtx);
  const { onOpenLink } = useContext(MarkdownCtx);
  if (inPre || inLink || !onOpenLink || props.className) {
    return <code className={props.className}>{props.children}</code>;
  }
  const raw = typeof props.children === "string" ? props.children.trim() : "";
  if (!raw || !looksLikeWorkspaceFileRef(raw)) {
    return <code>{props.children}</code>;
  }
  return (
    <button
      type="button"
      className={styles.codeLink}
      title={`打开 ${raw}`}
      onClick={() => onOpenLink(raw)}
    >
      <code>{raw}</code>
    </button>
  );
}

/** 保持静态稳定引用，杜绝流式输出结束时 React 整棵卸载重挂载代码块、表格与 Mermaid 图表。 */
const MARKDOWN_COMPONENTS: Components = {
  pre: ({ node, children }) => (
    <CodeBlock node={node as HastNode | undefined}>{children}</CodeBlock>
  ),
  code: ({ className, children }) => <InlineCode className={className}>{children}</InlineCode>,
  table: ({ children }) => (
    <div className={styles.tableWrap}>
      <table>{children}</table>
    </div>
  ),
  a: ({ href, children }) => <SafeLink href={href}>{children}</SafeLink>,
  img: ({ src, alt }) => <SafeImage src={src} alt={alt} />,
};

/** 仅允许安全白名单 HTML（含 `<details>/<summary>` 折叠块与 `file:` 本地文件链接/图片）并保留数学与代码语言类名。 */
const SANITIZE_SCHEMA = {
  ...defaultSchema,
  protocols: {
    ...defaultSchema.protocols,
    href: [...(defaultSchema.protocols?.href ?? []), "file"],
    src: [...(defaultSchema.protocols?.src ?? []), "file"],
  },
  tagNames: [...(defaultSchema.tagNames ?? []), "details", "summary"],
  attributes: {
    ...defaultSchema.attributes,
    details: ["open"],
    code: [
      ...(defaultSchema.attributes?.code ?? []),
      ["className", /^language-/, "math-inline", "math-display"],
    ],
    span: [...(defaultSchema.attributes?.span ?? []), ["className", "math-inline", "math-display"]],
    div: [...(defaultSchema.attributes?.div ?? []), ["className", "math-display"]],
  },
};

// 禁用单波浪线 `~` 删除线，避免中文范围表达（如 `1~3 秒`、`几万~十几万`）被误判为 `<del>` 并破坏加粗配对。
const REMARK: Options["remarkPlugins"] = [
  remarkCjkEmphasis,
  [remarkGfm, { singleTilde: false }],
  remarkMath,
  remarkSafeMath,
];
const REHYPE: Options["rehypePlugins"] = [
  rehypeRaw,
  rehypeProtectLocalLinks,
  [rehypeSanitize, SANITIZE_SCHEMA],
  [rehypeKatex, { throwOnError: false, strict: false, errorColor: "inherit", trust: false }],
  [rehypeHighlight, { detect: false, ignoreMissing: true }],
];
// 流式末尾活跃块跳过整段语法高亮，待该块闭合或回复完成瞬间自动切入完整高亮，大幅降低流式 CPU 占用。
const REHYPE_STREAMING_TAIL: Options["rehypePlugins"] = [
  rehypeRaw,
  rehypeProtectLocalLinks,
  [rehypeSanitize, SANITIZE_SCHEMA],
  [rehypeKatex, { throwOnError: false, strict: false, errorColor: "inherit", trust: false }],
];

/** 统计一行里真实的 `<details>` 开闭次数，跳过反引号行内代码。 */
function scanDetailsDepth(line: string, depth: number): number {
  let i = 0;
  while (i < line.length) {
    if (line[i] === "`") {
      let ticks = 1;
      while (line[i + ticks] === "`") ticks += 1;
      const end = line.indexOf("`".repeat(ticks), i + ticks);
      if (end < 0) return depth;
      i = end + ticks;
      continue;
    }
    const rest = line.slice(i);
    const open = /^<details(?=[\s>/])/i.exec(rest);
    if (open) {
      depth += 1;
      i += open[0].length;
      continue;
    }
    const close = /^<\/details>/i.exec(rest);
    if (close) {
      depth = Math.max(0, depth - 1);
      i += close[0].length;
      continue;
    }
    i += 1;
  }
  return depth;
}

/** 流式分块器：按顶层空行切分独立块（严格保护围栏代码块、`$$` 公式块与 `<details>` 折叠块），使已定稿块零重解析。 */
export function splitStreamingBlocks(source: string): string[] {
  const lines = source.split("\n");
  const blocks: string[] = [];
  let buf: string[] = [];
  let fenceCloseRe: RegExp | null = null;
  let inMathBlock = false;
  let detailsDepth = 0;

  for (const line of lines) {
    if (fenceCloseRe) {
      buf.push(line);
      if (fenceCloseRe.test(line)) fenceCloseRe = null;
      continue;
    }
    const closeRe = matchFenceOpen(line);
    if (closeRe) {
      fenceCloseRe = closeRe;
      buf.push(line);
      continue;
    }
    if (/^[ \t]*\$\$[ \t]*$/.test(line)) {
      inMathBlock = !inMathBlock;
      buf.push(line);
      continue;
    }
    detailsDepth = scanDetailsDepth(line, detailsDepth);

    if (!inMathBlock && detailsDepth === 0 && line.trim() === "") {
      if (buf.length > 0) {
        blocks.push(buf.join("\n"));
        buf = [];
      }
      continue;
    }
    buf.push(line);
  }
  if (buf.length > 0) blocks.push(buf.join("\n"));
  return blocks.length > 0 ? blocks : [source];
}

const MarkdownBlock = memo(function MarkdownBlock(props: { source: string; light?: boolean }) {
  return (
    <ReactMarkdown
      remarkPlugins={REMARK}
      rehypePlugins={props.light ? REHYPE_STREAMING_TAIL : REHYPE}
      urlTransform={safeUrlTransform}
      components={MARKDOWN_COMPONENTS}
    >
      {props.source}
    </ReactMarkdown>
  );
});

export const Markdown = memo(function Markdown(props: {
  text: string;
  streaming?: boolean;
  onOpenLink?: (url: string) => void;
  onResolveImage?: (src: string) => Promise<string | null>;
  onCopy?: (text: string) => Promise<boolean>;
}) {
  const { onOpenLink, onResolveImage, onCopy, streaming = false } = props;
  const source = useMemo(() => normalizeMathDelimiters(props.text), [props.text]);
  const blocks = useMemo(
    () => (source.length > 320 ? splitStreamingBlocks(source) : null),
    [source],
  );
  const runtime = useMemo<MarkdownRuntime>(
    () => ({ streaming, onOpenLink, onResolveImage, onCopy }),
    [streaming, onOpenLink, onResolveImage, onCopy],
  );

  return (
    <MarkdownCtx.Provider value={runtime}>
      <div className={streaming ? `${styles.md} ${styles.streaming}` : styles.md}>
        {blocks && blocks.length > 1 ? (
          blocks.map((block, idx) => (
            <MarkdownBlock
              key={idx}
              source={block}
              light={streaming && idx === blocks.length - 1}
            />
          ))
        ) : (
          <MarkdownBlock source={source} light={streaming} />
        )}
      </div>
    </MarkdownCtx.Provider>
  );
});
