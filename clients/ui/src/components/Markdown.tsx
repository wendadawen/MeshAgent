// Markdown 正文：面向 AI 工程输出的完整富文本管线（GFM 宽表、LaTeX 公式、Mermaid 图表、受控折叠块与代码高亮）。

import {
  createContext,
  memo,
  useCallback,
  useContext,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type ClipboardEvent,
  type ReactNode,
  type RefObject,
} from "react";
import ReactMarkdown, { type Components, type Options } from "react-markdown";
import rehypeRaw from "rehype-raw";
import rehypeSanitize, { defaultSchema } from "rehype-sanitize";
import remarkGfm from "remark-gfm";
import remarkMath from "remark-math";
import { extractLatexSelectionText } from "./katexCopy";
import { getRehypeKatexPlugin, useKatexReady } from "./katexLoader";
import {
  createStreamingBlockCache,
  hasCrossBlockDefinitions,
  updateStreamingBlocks,
} from "./markdownBlocks";
import { splitGrowing } from "./markdownGrowing";
import { MarkdownBlockquote } from "./markdownCallout";
import {
  CodeBlock,
  InPreCtx,
  MarkdownCtx,
  MarkdownTable,
  rehypeCleanCodeText,
  rehypeHoistParagraphBlocks,
  rehypeLimitCodeHighlight,
  type HastNode,
  type MarkdownRuntime,
} from "./MarkdownCodeBlock";
import {
  isSafeImageUrl,
  LOCAL_DATA_IMG_PREFIX_RE,
  LOCAL_FILE_URI_RE,
  LOCAL_HREF_PREFIX_RE,
  looksLikeWorkspaceFileRef,
  PROTOCOL_RELATIVE_RE,
  rehypePrefixIds,
  rehypeProtectLocalLinks,
  resolveSafeHref,
  SAFE_DATA_IMAGE_RE,
  safeUrlTransform,
  stripControlAndTrim,
  UNSAFE_HREF_RE,
  unwrapProtectedLocal,
} from "./markdownSecurity";
import { normalizeMarkdownBlock } from "./markdownLists";
import { remarkCjkEmphasis } from "./remarkCjkEmphasis";
import { remarkSafeMath } from "./remarkSafeMath";
import {
  extractFenceLanguages,
  isSyntaxLanguageReady,
  syntaxLowlight,
  useSyntaxLanguages,
} from "./syntax";
import { rehypeEnhanceSyntax } from "./syntaxEnhance";
import styles from "./Markdown.module.css";

export { looksLikeWorkspaceFileRef, resolveSafeHref };

const InLinkCtx = createContext(false);

function SafeLink(props: { href?: string; children?: ReactNode }) {
  const { onOpenLink } = useContext(MarkdownCtx);
  const clean = resolveSafeHref(props.href);
  const isSafe = clean !== null;
  const isFileUri = Boolean(clean && LOCAL_FILE_URI_RE.test(clean));
  const isHttp = Boolean(clean && /^https?:\/\//i.test(clean));
  const allowNativeHref = Boolean(
    clean && (/^(?:https?:|mailto:|tel:)/i.test(clean) || clean.startsWith("#")),
  );
  const blockedRelative = isSafe && !allowNativeHref && !onOpenLink;
  // 始终不向 DOM 暴露裸 file:/// href；无 onOpenLink 时亦屏蔽相对路径原生导航防 WebView 跳转。
  const domHref = isFileUri || blockedRelative ? undefined : (clean ?? undefined);
  const interactiveFile = isFileUri && Boolean(onOpenLink);
  const intercept = (e: { preventDefault: () => void }) => {
    if (!isSafe || blockedRelative || (isFileUri && !onOpenLink)) {
      e.preventDefault();
    } else if (onOpenLink) {
      e.preventDefault();
      onOpenLink(clean);
    }
  };
  return (
    <a
      href={domHref}
      title={isFileUri ? (onOpenLink ? (clean ?? undefined) : undefined) : domHref}
      role={interactiveFile ? "link" : undefined}
      tabIndex={interactiveFile ? 0 : undefined}
      target={isHttp && !onOpenLink ? "_blank" : undefined}
      rel={isHttp && !onOpenLink ? "noreferrer" : undefined}
      onClick={intercept}
      onAuxClick={(e) => e.button === 1 && intercept(e)}
      onKeyDown={
        interactiveFile
          ? (e) => {
              if (e.key === "Enter" || e.key === " ") {
                e.preventDefault();
                onOpenLink?.(clean!);
              }
            }
          : undefined
      }
    >
      <InLinkCtx.Provider value={true}>{props.children}</InLinkCtx.Provider>
    </a>
  );
}

function SafeImage(props: { src?: string; alt?: string }) {
  const inLink = useContext(InLinkCtx);
  const { onResolveImage, onPreviewImage } = useContext(MarkdownCtx);
  const rawSrc = stripControlAndTrim(props.src ?? "");
  const raw = LOCAL_DATA_IMG_PREFIX_RE.test(rawSrc)
    ? stripControlAndTrim(rawSrc.replace(LOCAL_DATA_IMG_PREFIX_RE, ""))
    : LOCAL_HREF_PREFIX_RE.test(rawSrc)
      ? (unwrapProtectedLocal(rawSrc) ?? "")
      : rawSrc;
  const directSafe =
    /^https?:/i.test(raw) || SAFE_DATA_IMAGE_RE.test(raw) ? isSafeImageUrl(raw) : null;
  const [resolved, setResolved] = useState<string | null>(directSafe);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    setFailed(false);
    if (directSafe) {
      setResolved(directSafe);
      return;
    }
    setResolved(null);
    if (!raw || !onResolveImage || UNSAFE_HREF_RE.test(raw) || PROTOCOL_RELATIVE_RE.test(raw))
      return;
    let alive = true;
    void onResolveImage(raw)
      .then((url) => {
        if (alive) setResolved(isSafeImageUrl(url, { allowBase64Svg: true }));
      })
      .catch(() => {
        if (alive) setResolved(null);
      });
    return () => {
      alive = false;
    };
  }, [raw, directSafe, onResolveImage]);

  if (!resolved) return null;
  if (failed) {
    return (
      <span className={styles.imgFallback} role="img" aria-label={props.alt || "图片加载失败"}>
        {props.alt ? `图片加载失败：${props.alt}` : "图片加载失败"}
      </span>
    );
  }
  const remote = /^https?:/i.test(resolved);
  const imgEl = (
    <img
      src={resolved}
      alt={props.alt ?? ""}
      loading="lazy"
      onError={() => setFailed(true)}
      {...(remote ? { referrerPolicy: "no-referrer" as const } : {})}
    />
  );
  if (!onPreviewImage || inLink) return imgEl;
  const title = props.alt ? `查看大图：${props.alt}` : "查看大图";
  return (
    <button
      type="button"
      className={styles.imgBtn}
      title={title}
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
  const raw =
    !inPre && !inLink && onOpenLink && !props.className && typeof props.children === "string"
      ? props.children.trim()
      : "";
  if (!raw || !looksLikeWorkspaceFileRef(raw))
    return <code className={props.className}>{props.children}</code>;
  return (
    <button
      type="button"
      className={styles.codeLink}
      title={`打开 ${raw}`}
      onClick={() => onOpenLink?.(raw)}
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

/** 仅允许安全白名单 HTML（含 `<details>/<summary>` 与 `file:` 链接）；禁止原始 span/div 伪造 math 类绕过定界符。 */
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
  },
};

const REMARK_GFM: NonNullable<Options["remarkPlugins"]>[number] = [
  remarkGfm,
  { singleTilde: false },
];
const REHYPE_SANITIZE_PLUGIN: NonNullable<Options["rehypePlugins"]>[number] = [
  rehypeSanitize,
  SANITIZE_SCHEMA,
];

function extractCodeText(node: HastNode): string {
  if (node.type === "text") return node.value ?? "";
  return (node.children ?? []).map(extractCodeText).join("");
}

/** 复用全局单源 `syntaxLowlight` 实施代码块高亮，彻底规避 `rehype-highlight` 静态拉入全量 `common` 语法与重复建实例。 */
function rehypeSyntaxHighlight() {
  return (tree: HastNode) => {
    const visit = (node: HastNode, inPre: boolean) => {
      if (node.type === "element" && node.tagName === "code" && inPre) {
        const classes = Array.isArray(node.properties?.className)
          ? node.properties.className.filter((c): c is string => typeof c === "string")
          : [];
        if (classes.includes("no-highlight") || classes.includes("nohighlight")) return;
        const langClass = classes.find((c) => c.startsWith("language-") || c.startsWith("lang-"));
        if (!langClass) return;
        const lang = langClass.startsWith("language-")
          ? langClass.slice("language-".length).toLowerCase()
          : langClass.slice("lang-".length).toLowerCase();
        if (
          !lang ||
          lang === "text" ||
          lang === "plaintext" ||
          lang === "mermaid" ||
          lang === "carousel" ||
          !isSyntaxLanguageReady(lang)
        ) {
          return;
        }
        try {
          const highlighted = syntaxLowlight.highlight(lang, extractCodeText(node));
          node.children = highlighted.children as unknown as HastNode[];
          if (!classes.includes("hljs")) {
            node.properties = { ...node.properties, className: [...classes, "hljs"] };
          }
        } catch {
          // 忽略单个代码块语法异常
        }
        return;
      }
      if (Array.isArray(node.children)) {
        const nextInPre = node.type === "element" && node.tagName === "pre";
        for (const child of node.children) visit(child, nextInPre);
      }
    };
    visit(tree, false);
  };
}

const REMARK_CACHE = new Map<number, Options["remarkPlugins"]>();
const REHYPE_CACHE = new Map<number, Options["rehypePlugins"]>();

function getRemarkPlugins(hasStar: boolean, hasMath: boolean): Options["remarkPlugins"] {
  const key = (hasStar ? 1 : 0) | (hasMath ? 2 : 0);
  let plugins = REMARK_CACHE.get(key);
  if (!plugins) {
    plugins = [];
    plugins.push(REMARK_GFM);
    if (hasStar) plugins.push(remarkCjkEmphasis);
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
  idPrefix?: string,
): Options["rehypePlugins"] {
  const katexPlugin = hasMath ? getRehypeKatexPlugin() : null;
  const applyMath = Boolean(hasMath && katexPlugin);
  if (idPrefix) {
    const plugins: NonNullable<Options["rehypePlugins"]> = [];
    if (hasHtml) {
      plugins.push(
        rehypeRaw,
        rehypeProtectLocalLinks,
        REHYPE_SANITIZE_PLUGIN,
        rehypeHoistParagraphBlocks,
      );
    }
    plugins.push(() => rehypePrefixIds(idPrefix));
    if (applyMath && katexPlugin) plugins.push(katexPlugin);
    if (needHighlight) {
      plugins.push(rehypeCleanCodeText);
      plugins.push(rehypeLimitCodeHighlight);
      plugins.push(rehypeSyntaxHighlight);
      plugins.push(rehypeEnhanceSyntax);
    }
    return plugins;
  }
  const key = (hasHtml ? 1 : 0) | (applyMath ? 2 : 0) | (needHighlight ? 4 : 0);
  let plugins = REHYPE_CACHE.get(key);
  if (!plugins) {
    plugins = [];
    if (hasHtml) {
      plugins.push(
        rehypeRaw,
        rehypeProtectLocalLinks,
        REHYPE_SANITIZE_PLUGIN,
        rehypeHoistParagraphBlocks,
      );
    }
    if (applyMath && katexPlugin) plugins.push(katexPlugin);
    if (needHighlight) {
      plugins.push(rehypeCleanCodeText);
      plugins.push(rehypeLimitCodeHighlight);
      plugins.push(rehypeSyntaxHighlight);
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
    completedBlockCache.delete(source);
    completedBlockCache.set(source, cached);
    return cached;
  }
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

type Unwrap = "list" | "thead" | "tbody";

/** 去掉最外层的列表或表格标签，只留列表项或表格行，供多组拼进同一个外层。 */
const unwrapPlugin = (kind: Unwrap) => () => (tree: HastNode) => {
  const find = (node: HastNode, tags: readonly string[]) =>
    node.children?.find((c) => c.type === "element" && tags.includes(c.tagName ?? ""));
  const outer = find(tree, kind === "list" ? ["ul", "ol"] : ["table"]);
  const inner = outer && kind !== "list" ? find(outer, [kind]) : outer;
  // 表格与列表的标签之间不能有空白文本。
  tree.children = inner?.children?.filter((c) => c.type === "element") ?? [];
};
const UNWRAP_PLUGINS = {
  list: unwrapPlugin("list"),
  thead: unwrapPlugin("thead"),
  tbody: unwrapPlugin("tbody"),
};

const MarkdownBlock = memo(function MarkdownBlock(props: {
  source: string;
  light?: boolean;
  allowCache?: boolean;
  idPrefix: string;
  unwrap?: Unwrap;
}) {
  const { source, light = false, allowCache = true, idPrefix, unwrap } = props;
  const hasStar = source.includes("*") || source.includes("~~") || source.includes("_");
  const hasMath = source.includes("$") || source.includes("\\(") || source.includes("\\[");
  const hasHtml = source.includes("<");
  const hasFence = source.includes("```") || source.includes("~~~");
  const wantMath = !light && hasMath;
  const katexReady = useKatexReady(wantMath);
  const fenceLangs = useMemo(
    () => (!light && hasFence ? extractFenceLanguages(source) : []),
    [light, hasFence, source],
  );
  const syntaxReady = useSyntaxLanguages(fenceLangs);

  const { remarkPlugins, rehypePlugins, cacheable } = useMemo(() => {
    const needsIdPrefix = source.includes("[^") || /\bid\s*=/i.test(source);
    const applyMath = wantMath && katexReady;
    const applyHtml = !light && hasHtml;
    const applyHighlight = !light && hasFence;
    const plugins = getRehypePlugins(
      applyHtml,
      applyMath,
      applyHighlight,
      needsIdPrefix ? idPrefix : undefined,
    );
    return {
      remarkPlugins: getRemarkPlugins(hasStar, applyMath),
      rehypePlugins: unwrap ? [...(plugins ?? []), UNWRAP_PLUGINS[unwrap]] : plugins,
      cacheable:
        allowCache &&
        !light &&
        !needsIdPrefix &&
        (!wantMath || katexReady) &&
        syntaxReady &&
        (source.length >= 120 || hasFence || hasMath),
    };
  }, [
    source,
    light,
    allowCache,
    idPrefix,
    unwrap,
    hasStar,
    hasMath,
    wantMath,
    katexReady,
    hasHtml,
    hasFence,
    syntaxReady,
  ]);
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
  }, [cacheable, source, remarkPlugins, rehypePlugins, syntaxReady]);
});

/** 流式输出中的一块：长列表与长表格分组渲染，只有最后一组随新内容重新解析。 */
const StreamingBlock = memo(function StreamingBlock(props: {
  source: string;
  light: boolean;
  allowCache: boolean;
  idPrefix: string;
}) {
  const { source, light, allowCache, idPrefix } = props;
  const growing = useMemo(() => splitGrowing(source), [source]);
  if (!growing)
    return (
      <MarkdownBlock source={source} light={light} allowCache={allowCache} idPrefix={idPrefix} />
    );
  const part = (text: string, key: string, unwrap?: Unwrap, tail = false) => (
    <MarkdownBlock
      key={key}
      source={text}
      light={light && tail}
      allowCache={false}
      idPrefix={`${idPrefix}-${key}`}
      unwrap={unwrap}
    />
  );
  const groups = growing.groups.map((text, i) =>
    part(
      text,
      `g${i}`,
      growing.kind === "list" ? "list" : "tbody",
      i === growing.groups.length - 1,
    ),
  );
  const className = growing.kind === "list" && growing.task ? "contains-task-list" : undefined;
  return (
    <>
      {growing.lead ? part(growing.lead, "lead") : null}
      {growing.kind === "table" ? (
        <MarkdownTable>
          <thead>{part(growing.head, "head", "thead")}</thead>
          <tbody>{groups}</tbody>
        </MarkdownTable>
      ) : growing.ordered ? (
        <ol start={growing.start === 1 ? undefined : growing.start} className={className}>
          {groups}
        </ol>
      ) : (
        <ul className={className}>{groups}</ul>
      )}
    </>
  );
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
  const rawId = useId();
  const idPrefix = useMemo(() => `md-${rawId.replace(/[^a-zA-Z0-9_-]/g, "")}`, [rawId]);
  const blockCacheRef = useRef(createStreamingBlockCache());
  const stickyBlocksRef = useRef<string[] | null>(null);

  const { blocks, fullSource, allowCache } = useMemo(() => {
    if (streaming && props.text.length > 320) {
      const next = updateStreamingBlocks(blockCacheRef.current, props.text);
      stickyBlocksRef.current = next;
      return { blocks: next, fullSource: "", allowCache: false };
    }
    if (
      !streaming &&
      stickyBlocksRef.current &&
      props.text === blockCacheRef.current.rawSource &&
      !hasCrossBlockDefinitions(props.text)
    ) {
      return { blocks: stickyBlocksRef.current, fullSource: "", allowCache: false };
    }
    stickyBlocksRef.current = null;
    return {
      blocks: null,
      fullSource: normalizeMarkdownBlock(props.text),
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
      renderSlide: (slide: string, idx: number) => (
        <MarkdownCtx.Provider value={slideRuntime}>
          <MarkdownBlock
            source={normalizeMarkdownBlock(slide)}
            light={streaming}
            allowCache={!streaming}
            idPrefix={`${idPrefix}-s${idx}`}
          />
        </MarkdownCtx.Provider>
      ),
    }),
    [slideRuntime, streaming, idPrefix],
  );

  const onCopySelection = useCallback((e: ClipboardEvent<HTMLDivElement>) => {
    const latex = extractLatexSelectionText(e.currentTarget);
    if (latex === null) return;
    e.clipboardData.setData("text/plain", latex);
    e.preventDefault();
  }, []);
  const renderedBlocks = blocks ? (
    blocks.map((block, idx) => (
      <StreamingBlock
        key={idx}
        source={block}
        light={streaming && idx === blocks.length - 1}
        allowCache={!streaming && blocks.length === 1}
        idPrefix={blocks.length > 1 ? `${idPrefix}-b${idx}` : idPrefix}
      />
    ))
  ) : (
    <MarkdownBlock source={fullSource} allowCache={allowCache} idPrefix={idPrefix} />
  );

  return (
    <MarkdownCtx.Provider value={runtime}>
      <div
        ref={containerRef}
        className={streaming ? `${styles.md} ${styles.streaming}` : styles.md}
        onCopy={onCopySelection}
      >
        {renderedBlocks}
      </div>
    </MarkdownCtx.Provider>
  );
});
