// Markdown 正文：面向 AI 工程输出的完整富文本管线（GFM 宽表、LaTeX 公式、Mermaid 图表、受控折叠块与代码高亮）。

import "katex/dist/katex.min.css";
import {
  createContext,
  memo,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ClipboardEvent,
  type ReactNode,
  type RefObject,
} from "react";
import ReactMarkdown, { defaultUrlTransform, type Components, type Options } from "react-markdown";
import rehypeHighlight from "rehype-highlight";
import rehypeKatex from "rehype-katex";
import rehypeRaw from "rehype-raw";
import rehypeSanitize, { defaultSchema } from "rehype-sanitize";
import remarkGfm from "remark-gfm";
import remarkMath from "remark-math";
import { extractLatexSelectionText } from "./katexCopy";
import {
  createStreamingBlockCache,
  hasCrossBlockDefinitions,
  updateStreamingBlocks,
} from "./markdownBlocks";
import { MarkdownBlockquote } from "./markdownCallout";
import {
  CodeBlock,
  InPreCtx,
  MarkdownCtx,
  MarkdownTable,
  rehypeLimitCodeHighlight,
  type HastNode,
  type MarkdownRuntime,
} from "./MarkdownCodeBlock";
import { remarkCjkEmphasis } from "./remarkCjkEmphasis";
import { normalizeMathDelimiters, remarkSafeMath } from "./remarkSafeMath";
import { SYNTAX_LANGUAGES } from "./syntax";
import { rehypeEnhanceSyntax } from "./syntaxEnhance";
import { SYNTAX_ALIASES } from "./syntaxVocab";
import styles from "./Markdown.module.css";

const InLinkCtx = createContext(false);

// 完整路径（含 `/`）或附带显式行号时允许的工作区文件扩展名。
const PATH_FILE_EXT_RE =
  /\.(?:tsx?|jsx?|mjs|cjs|mts|cts|rs|zig|py[iwx]?|pxd|bzl|bazel|go|java|kt|kts|scala|groovy|dart|swift|rb|php|lua|pl|pm|jl|ex|exs|erl|hs|ml|mli|clj|c|cc|cpp|cxx|h|hh|hpp|hxx|ipp|tpp|inl|ixx|cppm|xpu|xh|cu|cuh|hip|cl|metal|sycl|mm|m|cs|css|scss|less|html?|xhtml|vue|svelte|astro|json[c5l]?|ndjson|toml|ya?ml|mdx?|tex|sh|bash|zsh|fish|ps1|bat|cmd|sql|xml|svg|plist|csv|tsv|pdf|txt|lock|proto|thrift|graphql|gql|cmake|mk|mak|ninja|gradle|ini|cfg|conf|properties|env|nix|vim|glsl|vert|frag|comp|hlsl|wgsl|ll|mlir|td|ptx|asm|s|v|sv|svh|vhd|vhdl|dockerfile|makefile|diff|patch)$/i;
// 无 `/` 且无行号时的安全扩展名：排除易与对象属性/方法/ccTLD 域名冲突的短后缀（.env/.json/.go/.lock/.h/.c/.rs/.sh/.ts/.js/.py 等）。
const BARE_SAFE_EXT_RE =
  /\.(?:tsx|jsx|mjs|cjs|java|kt|kts|swift|cpp|hpp|scss|less|vue|svelte|jsonc|toml|ya?ml|mdx?|bash|zsh|sql|xml|svg|csv|tsv|pdf|txt|proto|gradle|dockerfile|makefile)$/i;
// 复合工程后缀（如 `vite.config.ts`、`FilesTab.module.css`、`index.d.ts`），与对象属性链天然无交集。
const BARE_COMPOUND_EXT_RE =
  /\.(?:config|conf|module|test|spec|d)\.(?:tsx?|jsx?|mjs|cjs|css|scss|json)$/i;
// 无扩展名工作区常见根文件白名单（已剔除被扩展名规则覆盖的冗余项）。
const BARE_KNOWN_NAMES = new Set(["Makefile", "Dockerfile", "LICENSE"]);
// 使用歧义后缀（`.json`/`.lock`/`.html`）但高置信度属于项目根目录清单的文件名。
const BARE_ROOT_MANIFESTS = new Set(
  "package.json package-lock.json tsconfig.json Cargo.lock yarn.lock poetry.lock uv.lock Gemfile.lock flake.lock composer.json deno.json biome.json turbo.json vercel.json tauri.conf.json index.html".split(
    " ",
  ),
);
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

const CONTROL_CHAR_RE = /[\u0000-\u001f\u007f]/g;
const UNSAFE_HREF_RE = /^(javascript|vbscript|data|blob):/i;
const SAFE_EXTERNAL_SCHEME_RE = /^(https?:|mailto:|tel:)/i;
const LOCAL_FILE_URI_RE = /^file:\/\/(?:localhost)?\//i;
const HAS_SCHEME_RE = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;
const LOCAL_HREF_PREFIX = "file://mesh-local/";
const LOCAL_HREF_PREFIX_RE = /^file:\/\/mesh-local\//i;
const LOCAL_HREF_RE = new RegExp(
  `^(?:[a-zA-Z]:[\\\\/][^\\s<>|"'?*]+|(?:Makefile|Dockerfile|LICENSE|[\\p{L}\\p{N}._-]*[\\p{L}\\p{N}_]\\.[A-Za-z0-9]+)${COLON_LINE_SRC})$`,
  "iu",
);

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
  if (LOCAL_FILE_URI_RE.test(cleaned) || isProtectedLocalHref(cleaned) || /^tel:/i.test(cleaned)) {
    return cleaned;
  }
  return defaultUrlTransform(cleaned);
}

function SafeLink(props: { href?: string; children?: ReactNode }) {
  const { onOpenLink } = useContext(MarkdownCtx);
  const clean = resolveSafeHref(props.href);
  const isSafe = clean !== null;
  const isHttp = Boolean(clean && /^https?:\/\//i.test(clean));
  const intercept = (e: { preventDefault: () => void }) => {
    if (!isSafe) {
      e.preventDefault();
    } else if (onOpenLink) {
      e.preventDefault();
      onOpenLink(clean);
    }
  };
  return (
    <a
      href={clean ?? undefined}
      title={clean ?? undefined}
      target={isHttp && !onOpenLink ? "_blank" : undefined}
      rel={isHttp && !onOpenLink ? "noreferrer" : undefined}
      onClick={intercept}
      onAuxClick={(e) => {
        if (e.button === 1) intercept(e);
      }}
    >
      <InLinkCtx.Provider value={true}>{props.children}</InLinkCtx.Provider>
    </a>
  );
}

function SafeImage(props: { src?: string; alt?: string }) {
  const { onResolveImage, onPreviewImage } = useContext(MarkdownCtx);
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
    void onResolveImage(raw)
      .then((url) => {
        if (alive) setResolved(url);
      })
      .catch(() => {
        if (alive) setResolved(null);
      });
    return () => {
      alive = false;
    };
  }, [raw, isDirect, onResolveImage]);

  if (!resolved) return null;
  const remote = /^https?:/i.test(resolved);
  const imgEl = (
    <img
      src={resolved}
      alt={props.alt ?? ""}
      loading="lazy"
      {...(remote ? { referrerPolicy: "no-referrer" as const } : {})}
    />
  );
  if (!onPreviewImage) return imgEl;
  return (
    <button
      type="button"
      className={styles.imgBtn}
      title={props.alt ? `查看大图：${props.alt}` : "查看大图"}
      onClick={() => onPreviewImage(resolved)}
    >
      {imgEl}
    </button>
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
  blockquote: ({ children }) => <MarkdownBlockquote>{children}</MarkdownBlockquote>,
  table: ({ children }) => <MarkdownTable>{children}</MarkdownTable>,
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
const REMARK_GFM: NonNullable<Options["remarkPlugins"]>[number] = [
  remarkGfm,
  { singleTilde: false },
];
const REHYPE_KATEX_PLUGIN: NonNullable<Options["rehypePlugins"]>[number] = [
  rehypeKatex,
  { throwOnError: false, strict: false, errorColor: "inherit", trust: false },
];
const REHYPE_SANITIZE_PLUGIN: NonNullable<Options["rehypePlugins"]>[number] = [
  rehypeSanitize,
  SANITIZE_SCHEMA,
];
const REHYPE_HIGHLIGHT_PLUGIN: NonNullable<Options["rehypePlugins"]>[number] = [
  rehypeHighlight,
  { detect: false, languages: SYNTAX_LANGUAGES, aliases: SYNTAX_ALIASES },
];

// 按内容特征缓存插件组合（bitmask）：纯文本跳过数学、HTML 清洗、KaTeX 与高亮，提速 3×+。
const REMARK_CACHE = new Map<number, Options["remarkPlugins"]>();
const REHYPE_CACHE = new Map<number, Options["rehypePlugins"]>();

function getRemarkPlugins(hasStar: boolean, hasMath: boolean): Options["remarkPlugins"] {
  const key = (hasStar ? 1 : 0) | (hasMath ? 2 : 0);
  let plugins = REMARK_CACHE.get(key);
  if (!plugins) {
    plugins = [];
    if (hasStar) plugins.push(remarkCjkEmphasis);
    plugins.push(REMARK_GFM);
    if (hasMath) {
      plugins.push(remarkMath);
      plugins.push(remarkSafeMath);
    }
    REMARK_CACHE.set(key, plugins);
  }
  return plugins;
}

function getRehypePlugins(
  hasHtml: boolean,
  hasMath: boolean,
  needHighlight: boolean,
): Options["rehypePlugins"] {
  const key = (hasHtml ? 1 : 0) | (hasMath ? 2 : 0) | (needHighlight ? 4 : 0);
  let plugins = REHYPE_CACHE.get(key);
  if (!plugins) {
    plugins = [];
    if (hasHtml) {
      plugins.push(rehypeRaw, rehypeProtectLocalLinks, REHYPE_SANITIZE_PLUGIN);
    }
    if (hasMath) plugins.push(REHYPE_KATEX_PLUGIN);
    if (needHighlight) {
      plugins.push(rehypeLimitCodeHighlight);
      plugins.push(REHYPE_HIGHLIGHT_PLUGIN);
      plugins.push(rehypeEnhanceSyntax);
    }
    REHYPE_CACHE.set(key, plugins);
  }
  return plugins;
}

const MAX_BLOCK_CACHE = 120;
const MAX_BLOCK_CACHE_CHARS = 512 * 1024;
const completedBlockCache = new Map<string, ReactNode>();
let completedBlockCacheChars = 0;

function getCachedMarkdownNode(
  source: string,
  remarkPlugins: Options["remarkPlugins"],
  rehypePlugins: Options["rehypePlugins"],
): ReactNode {
  const cached = completedBlockCache.get(source);
  if (cached !== undefined) {
    // 命中时移到末尾维护 LRU 顺序。
    completedBlockCache.delete(source);
    completedBlockCache.set(source, cached);
    return cached;
  }
  // react-markdown 同步渲染入口本身无 Hook，直接缓存产物树可让虚拟窗口回滚重挂 <0.2ms。
  const rendered = ReactMarkdown({
    remarkPlugins,
    rehypePlugins,
    urlTransform: safeUrlTransform,
    components: MARKDOWN_COMPONENTS,
    children: source,
  });
  if (source.length > MAX_BLOCK_CACHE_CHARS) return rendered;
  while (
    completedBlockCache.size >= MAX_BLOCK_CACHE ||
    completedBlockCacheChars + source.length > MAX_BLOCK_CACHE_CHARS
  ) {
    const oldest = completedBlockCache.keys().next().value;
    if (oldest === undefined) break;
    completedBlockCache.delete(oldest);
    completedBlockCacheChars -= oldest.length;
  }
  completedBlockCache.set(source, rendered);
  completedBlockCacheChars += source.length;
  return rendered;
}

const MarkdownBlock = memo(function MarkdownBlock(props: {
  source: string;
  light?: boolean;
  allowCache?: boolean;
}) {
  const { source, light = false, allowCache = true } = props;
  const { remarkPlugins, rehypePlugins, cacheable } = useMemo(() => {
    const hasStar = source.includes("*");
    const hasMath = source.includes("$") || source.includes("\\(") || source.includes("\\[");
    const hasHtml = source.includes("<");
    const hasFence = source.includes("```") || source.includes("~~~");
    return {
      remarkPlugins: getRemarkPlugins(hasStar, hasMath),
      rehypePlugins: getRehypePlugins(hasHtml, hasMath, !light && hasFence),
      cacheable: allowCache && !light && (source.length >= 120 || hasFence || hasMath),
    };
  }, [source, light, allowCache]);
  return useMemo(() => {
    if (cacheable) {
      return getCachedMarkdownNode(source, remarkPlugins, rehypePlugins);
    }
    return (
      <ReactMarkdown
        remarkPlugins={remarkPlugins}
        rehypePlugins={rehypePlugins}
        urlTransform={safeUrlTransform}
        components={MARKDOWN_COMPONENTS}
      >
        {source}
      </ReactMarkdown>
    );
  }, [cacheable, source, remarkPlugins, rehypePlugins]);
});

export const Markdown = memo(function Markdown(props: {
  text: string;
  streaming?: boolean;
  containerRef?: RefObject<HTMLDivElement | null>;
  onOpenLink?: (url: string) => void;
  onResolveImage?: (src: string) => Promise<string | null>;
  onPreviewImage?: (src: string) => void;
  onCopy?: (text: string) => Promise<boolean>;
}) {
  const {
    onOpenLink,
    onResolveImage,
    onPreviewImage,
    onCopy,
    streaming = false,
    containerRef,
  } = props;
  const blockCacheRef = useRef(createStreamingBlockCache());
  const stickyBlocksRef = useRef<string[] | null>(null);

  const { blocks, fullSource, allowCache } = useMemo(() => {
    if (streaming && props.text.length > 320) {
      const next = updateStreamingBlocks(blockCacheRef.current, props.text);
      stickyBlocksRef.current = next;
      // 流式态严禁写入全局定稿缓存，避免高频重写冲刷已定稿历史消息的 LRU 缓存。
      return { blocks: next, fullSource: "", allowCache: false };
    }
    if (
      !streaming &&
      stickyBlocksRef.current &&
      stickyBlocksRef.current.length > 1 &&
      props.text === blockCacheRef.current.rawSource &&
      !hasCrossBlockDefinitions(props.text)
    ) {
      // 无跨块引用定义/松散列表时一律原地定稿（仅末块切 light=false），保持前序块 props 稳定零重解析。
      return { blocks: stickyBlocksRef.current, fullSource: "", allowCache: false };
    }
    stickyBlocksRef.current = null;
    return {
      blocks: null,
      fullSource: normalizeMathDelimiters(props.text),
      allowCache: !streaming,
    };
  }, [streaming, props.text]);

  const slideRuntime = useMemo<MarkdownRuntime>(
    () => ({ streaming, onOpenLink, onResolveImage, onPreviewImage, onCopy }),
    [streaming, onOpenLink, onResolveImage, onPreviewImage, onCopy],
  );
  const runtime = useMemo<MarkdownRuntime>(
    () => ({
      ...slideRuntime,
      renderSlide: (slide: string) => (
        <MarkdownCtx.Provider value={slideRuntime}>
          <MarkdownBlock
            source={normalizeMathDelimiters(slide)}
            light={streaming}
            allowCache={!streaming}
          />
        </MarkdownCtx.Provider>
      ),
    }),
    [slideRuntime, streaming],
  );

  const onCopySelection = useCallback((e: ClipboardEvent<HTMLDivElement>) => {
    const latex = extractLatexSelectionText(e.currentTarget);
    if (latex === null) return;
    e.clipboardData.setData("text/plain", latex);
    e.preventDefault();
  }, []);

  return (
    <MarkdownCtx.Provider value={runtime}>
      <div
        ref={containerRef}
        className={streaming ? `${styles.md} ${styles.streaming}` : styles.md}
        onCopy={onCopySelection}
      >
        {blocks && blocks.length > 1 ? (
          blocks.map((block, idx) => (
            <MarkdownBlock
              key={idx}
              source={block}
              light={streaming && idx === blocks.length - 1}
              allowCache={allowCache}
            />
          ))
        ) : (
          <MarkdownBlock
            source={blocks ? (blocks[0] ?? "") : fullSource}
            light={streaming}
            allowCache={allowCache}
          />
        )}
      </div>
    </MarkdownCtx.Provider>
  );
});
